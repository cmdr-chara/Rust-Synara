//! Hidden git-ref checkpoint capture, ported from upstream `checkpointing/`.
//!
//! Upstream captures the workspace into hidden git refs
//! (`refs/synara/checkpoints/<thread>/<kind>/<token>`) at turn boundaries so
//! turn diffs and checkpoint revert never touch the user's own refs. The Rust
//! port precomputes diff blobs into `checkpoint_diff_blobs` at capture time
//! instead of recomputing them per RPC.
//!
//! Capture pipeline (mirrors `CheckpointStore.captureCheckpoint`): seed a
//! throwaway index from the working index (or `read-tree HEAD`), `add -A`,
//! `write-tree`, `commit-tree` with the current HEAD as parent, `update-ref`.
//! Nothing touches the user's index, worktree, or visible refs.

use base64::Engine;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use crate::orchestration_engine::open_state_rw;
use crate::todo::WsErr;

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

const REFS_PREFIX: &str = "refs/synara/checkpoints";
const DIFF_MAX_OUTPUT_BYTES: usize = 10_000_000;
const REFLOG_MAX_OUTPUT_BYTES: usize = 1_000_000;
const REFLOG_MAX_ENTRIES: usize = 1_000;
const HISTORY_INTEGRATION_MAX_TIPS: usize = 8;
const CHECKPOINT_HEAD_TRAILER: &str = "Synara-Head";
const CHECKPOINT_REFLOG_TRAILER: &str = "Synara-Head-Reflog";

// Upstream CheckpointStore passes a finite default timeout on every git call, so
// these operation names select the checkpoint admission class (commit/fetch/
// push/pull/clone still take long-class precedence inside classify_admission).
const OP_IS_REPOSITORY: &str = "CheckpointStore.isGitRepository";
const OP_RESOLVE_HEAD: &str = "CheckpointStore.resolveHeadCommit";
const OP_RESOLVE_CHECKPOINT: &str = "CheckpointStore.resolveCheckpointCommit";
const OP_RESOLVE_INDEX: &str = "CheckpointStore.resolveWorkingIndex";
const OP_CAPTURE: &str = "CheckpointStore.captureCheckpoint";
const OP_DIFF: &str = "CheckpointStore.diffCheckpoints";
const OP_CHANGED_PATHS: &str = "CheckpointStore.changedPaths";
const OP_RESTORE: &str = "CheckpointStore.restoreCheckpoint";
const OP_READ_REFLOG: &str = "CheckpointStore.readHeadReflog";
const OP_READ_METADATA: &str = "CheckpointStore.readCheckpointMetadata";
const OP_INTEGRATED_TIPS: &str = "CheckpointStore.resolveIntegratedHistoryTips";
const OP_MERGE_BASE: &str = "CheckpointStore.resolveIntegratedMergeBase";
const OP_AUTHORED_TARGET: &str = "CheckpointStore.resolveAuthoredDiffTarget";
const OP_DELETE_REFS: &str = "CheckpointStore.deleteCheckpointRefs";
#[cfg(test)]
const OP_TEST: &str = "CheckpointStore.test";

fn admit(
    cwd: &Path,
    operation: &str,
    args: &[&str],
) -> Result<crate::git_command_admission::AdmissionPermit, WsErr> {
    let cwd = cwd.to_string_lossy();
    crate::git_command_admission::acquire(operation, cwd.as_ref(), args, false)
}

fn encoded_token(value: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.as_bytes())
}

fn thread_token(thread_id: &str) -> String {
    encoded_token(thread_id)
}

/// Capture and restore must resolve the same repository, including linked worktrees.
pub(crate) fn workspace(conn: &Connection, thread: &str) -> Option<String> {
    conn.query_row(
        "SELECT COALESCE(NULLIF(t.worktree_path,''), NULLIF(t.associated_worktree_path,''), p.workspace_root)
         FROM projection_threads t JOIN projection_projects p ON p.project_id=t.project_id
         WHERE t.thread_id=?1 AND t.deleted_at IS NULL",
        params![thread], |r| r.get::<_, String>(0),
    ).ok().filter(|path| !path.trim().is_empty())
}

pub(crate) fn ref_for_turn(thread_id: &str, turn_count: i64) -> String {
    format!(
        "{REFS_PREFIX}/{}/turn/{turn_count}",
        thread_token(thread_id)
    )
}

pub(crate) fn ref_for_turn_start(thread_id: &str, turn_id: &str) -> String {
    format!(
        "{REFS_PREFIX}/{}/turn-start/{}",
        thread_token(thread_id),
        encoded_token(turn_id)
    )
}

pub(crate) fn ref_for_turn_live(thread_id: &str, turn_id: &str, revision: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(revision.as_bytes());
    let suffix = format!("{:x}", hasher.finalize());
    format!(
        "{REFS_PREFIX}/{}/turn-live/{}_{suffix}",
        thread_token(thread_id),
        encoded_token(turn_id)
    )
}

static RE_MANAGED_CHECKPOINT_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^refs/([A-Za-z0-9._-]+)/checkpoints/([A-Za-z0-9_-]+)/(turn|message-start|turn-start|turn-live|revert-rescue)/([A-Za-z0-9_-]+)$",
    )
    .unwrap()
});

fn managed_family_prefix_for_thread(value: &str, thread_id: &str) -> Option<String> {
    let captures = RE_MANAGED_CHECKPOINT_REF.captures(value)?;
    let namespace = captures.get(1)?.as_str();
    let thread = captures.get(2)?.as_str();
    let kind = captures.get(3)?.as_str();
    let value_token = captures.get(4)?.as_str();
    if kind == "turn" && !value_token.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if thread != thread_token(thread_id) {
        return None;
    }
    Some(format!("refs/{namespace}/checkpoints/{thread}"))
}

pub(crate) fn turn_ref_in_managed_family(
    reference: &str,
    thread_id: &str,
    turn_count: i64,
) -> Option<String> {
    let prefix = managed_family_prefix_for_thread(reference, thread_id)?;
    Some(format!("{prefix}/turn/{turn_count}"))
}

pub(crate) fn turn_start_ref_in_managed_family(
    reference: &str,
    thread_id: &str,
    turn_id: &str,
) -> Option<String> {
    let prefix = managed_family_prefix_for_thread(reference, thread_id)?;
    Some(format!("{prefix}/turn-start/{}", encoded_token(turn_id)))
}

pub(crate) fn ref_for_message_start(thread_id: &str, message_id: &str) -> String {
    format!(
        "{REFS_PREFIX}/{}/message-start/{}",
        thread_token(thread_id),
        encoded_token(message_id)
    )
}

pub(crate) fn is_managed_checkpoint_ref_for_thread(value: &str, thread_id: &str) -> bool {
    managed_family_prefix_for_thread(value, thread_id).is_some()
}

fn non_empty_ref(value: Option<&str>) -> Option<&str> {
    value.filter(|text| !text.trim().is_empty())
}

/// Upstream `checkpointRefsForThreadPurge`: collect every managed checkpoint
/// ref the thread owns — persisted turn refs, turn-start refs for each turn,
/// and message-start refs for each message — ignoring foreign or malformed refs.
pub(crate) fn checkpoint_refs_for_thread_purge(
    thread_id: &str,
    turn_rows: &[(Option<String>, Option<String>)],
    message_rows: &[Option<String>],
) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    let mut add_ref = |candidate: Option<&str>| {
        let Some(raw) = non_empty_ref(candidate) else {
            return;
        };
        if is_managed_checkpoint_ref_for_thread(raw, thread_id) && seen.insert(raw.to_string()) {
            refs.push(raw.to_string());
        }
    };
    for (turn_id, checkpoint_ref) in turn_rows {
        add_ref(checkpoint_ref.as_deref());
        if let Some(turn_id) = non_empty_ref(turn_id.as_deref()) {
            add_ref(Some(&ref_for_turn_start(thread_id, turn_id)));
        }
    }
    for message_id in message_rows {
        if let Some(message_id) = non_empty_ref(message_id.as_deref()) {
            add_ref(Some(&ref_for_message_start(thread_id, message_id)));
        }
    }
    refs
}

/// Upstream `CheckpointStore.deleteCheckpointRefs`: delete each selected ref
/// plus every turn-live capture under the thread prefix, tolerating already
/// missing refs but failing when git reports an actual deletion error.
pub(crate) fn delete_checkpoint_refs_for_thread_purge(
    cwd: &Path,
    thread_id: &str,
    checkpoint_refs: &[String],
) -> Result<(), WsErr> {
    let mut refs: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for reference in checkpoint_refs {
        if seen.insert(reference.clone()) {
            refs.push(reference.clone());
        }
    }
    let prefix = format!("{REFS_PREFIX}/{}/turn-live/", thread_token(thread_id));
    let listing = git(
        cwd,
        OP_DELETE_REFS,
        &["for-each-ref", "--format=%(refname)", &prefix],
        None,
    )?;
    if !listing.status.success() {
        return Err(err(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&listing.stderr).trim()
        )));
    }
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let reference = line.trim();
        if reference.starts_with(&prefix) && seen.insert(reference.to_string()) {
            refs.push(reference.to_string());
        }
    }
    let mut failures = Vec::new();
    for reference in &refs {
        let out = git(cwd, OP_DELETE_REFS, &["update-ref", "-d", reference], None)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit code {}", out.status.code().unwrap_or(-1))
            } else {
                stderr
            };
            failures.push(format!("{reference} ({detail})"));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(err(format!(
            "Failed to delete {} of {} checkpoint ref(s): {}",
            failures.len(),
            refs.len(),
            failures.join("; ")
        )))
    }
}

fn git(cwd: &Path, operation: &str, args: &[&str], env_index: Option<&Path>) -> Result<std::process::Output, WsErr> {
    let _admission = admit(cwd, operation, args)?;
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(cwd).args(args);
    if let Some(index) = env_index {
        cmd.env("GIT_INDEX_FILE", index);
        cmd.env("GIT_AUTHOR_NAME", "Synara");
        cmd.env("GIT_AUTHOR_EMAIL", "synara@users.noreply.github.com");
        cmd.env("GIT_COMMITTER_NAME", "Synara");
        cmd.env("GIT_COMMITTER_EMAIL", "synara@users.noreply.github.com");
    }
    cmd.output().map_err(|e| err(format!("git spawn: {e}")))
}

fn git_stdout(cwd: &Path, operation: &str, args: &[&str]) -> Option<String> {
    let _admission = admit(cwd, operation, args).ok()?;
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub(crate) fn is_git_repo(cwd: &Path) -> bool {
    git_stdout(
        cwd,
        OP_IS_REPOSITORY,
        &["rev-parse", "--is-inside-work-tree"],
    )
    .map(|v| v == "true")
    .unwrap_or(false)
}

fn head_commit(cwd: &Path) -> Option<String> {
    git_stdout(
        cwd,
        OP_RESOLVE_HEAD,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )
    .filter(|v| !v.is_empty())
}

fn ref_commit(cwd: &Path, reference: &str) -> Option<String> {
    git_stdout(
        cwd,
        OP_RESOLVE_CHECKPOINT,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{reference}^{{commit}}"),
        ],
    )
    .filter(|v| !v.is_empty())
}

pub(crate) fn has_checkpoint_ref(cwd: &Path, reference: &str) -> bool {
    ref_commit(cwd, reference).is_some()
}

fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_reflog_anchor(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn checkpoint_reflog_anchor(entry: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(entry.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn format_checkpoint_head_trailer(head: &str, reflog_entry: Option<&str>) -> String {
    let head_line = format!("{CHECKPOINT_HEAD_TRAILER}: {head}");
    match reflog_entry {
        None => head_line,
        Some(entry) => format!(
            "{head_line}\n{CHECKPOINT_REFLOG_TRAILER}: {}",
            checkpoint_reflog_anchor(entry)
        ),
    }
}

struct CheckpointCommitMetadata {
    head: Option<String>,
    reflog_anchor: Option<String>,
}

/// Reads HEAD and the reflog anchor from the checkpoint commit message.
fn parse_checkpoint_commit(raw: &str) -> CheckpointCommitMetadata {
    let message = raw
        .find("\n\n")
        .map(|index| &raw[index + 2..])
        .unwrap_or("");
    let mut head = None;
    let mut reflog_anchor = None;
    let head_prefix = format!("{CHECKPOINT_HEAD_TRAILER}: ");
    let reflog_prefix = format!("{CHECKPOINT_REFLOG_TRAILER}: ");
    for line in message.split('\n') {
        if let Some(value) = line.strip_prefix(&head_prefix) {
            let value = value.trim();
            head = if is_object_id(value) {
                Some(value.to_string())
            } else {
                None
            };
        } else if let Some(value) = line.strip_prefix(&reflog_prefix) {
            let value = value.trim();
            reflog_anchor = if is_reflog_anchor(value) {
                Some(value.to_string())
            } else {
                None
            };
        }
    }
    CheckpointCommitMetadata {
        head,
        reflog_anchor,
    }
}

fn read_checkpoint_metadata(cwd: &Path, commit_oid: &str) -> CheckpointCommitMetadata {
    let out = git(
        cwd,
        OP_READ_METADATA,
        &["cat-file", "commit", commit_oid],
        None,
    );
    match out {
        Ok(out) if out.status.success() => {
            parse_checkpoint_commit(&String::from_utf8_lossy(&out.stdout))
        }
        _ => CheckpointCommitMetadata {
            head: None,
            reflog_anchor: None,
        },
    }
}

fn read_head_reflog(cwd: &Path, limit: usize) -> Option<String> {
    let limit_text = limit.to_string();
    let args = [
        "reflog",
        "show",
        "--date=raw",
        "--no-color",
        "--no-decorate",
        "--no-show-signature",
        "--format=%H%x09%gD%x09%gs",
        "-z",
        "-n",
        limit_text.as_str(),
        "HEAD",
    ];
    let _admission = admit(cwd, OP_READ_REFLOG, &args).ok()?;
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let bytes = if out.stdout.len() > REFLOG_MAX_OUTPUT_BYTES {
        &out.stdout[..REFLOG_MAX_OUTPUT_BYTES]
    } else {
        &out.stdout
    };
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// Newest HEAD reflog record when it still points at `head_commit`.
fn newest_head_reflog_entry(cwd: &Path, head_commit: &str) -> Option<String> {
    let raw = read_head_reflog(cwd, 1)?;
    if !raw.starts_with(&format!("{head_commit}\t")) {
        return None;
    }
    Some(raw.split('\0').next().unwrap_or_default().to_string())
}

#[derive(Clone)]
struct HeadReflogEntry {
    head: String,
    action: String,
    anchor: String,
}

static RE_HEAD_AT_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^HEAD@\{[0-9]+ [+-][0-9]{4}\}$").unwrap());

static RE_REBASE_STEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:rebase|pull[^:]*) \((start|pick|continue|finish)\):").unwrap()
});
static RE_CHECKOUT_RESET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(checkout: moving from |reset: moving to )").unwrap());
static RE_FAST_FORWARD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(merge |pull[ :]).*: Fast-forward$").unwrap());
static RE_COMMIT_LIKE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(commit(?: \(merge\))?:|cherry-pick: |revert: |merge |pull[ :])").unwrap()
});
static RE_INTEGRATION_ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(commit|cherry-pick: |revert: |merge |pull[ :]|rebase \()").unwrap()
});

/// Rejects incomplete or ambiguous slices instead of treating dates as provenance.
fn checkpoint_head_transitions(
    raw: &str,
    from: &CheckpointCommitMetadata,
    to: &CheckpointCommitMetadata,
) -> Option<Vec<HeadReflogEntry>> {
    let from_head = from.head.as_deref()?;
    let to_head = to.head.as_deref()?;
    let from_anchor = from.reflog_anchor.as_deref()?;
    let to_anchor = to.reflog_anchor.as_deref()?;

    let mut entries = Vec::new();
    for record in raw.split('\0') {
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let head = parts.next()?;
        let ref_name = parts.next()?;
        let action = parts.next()?;
        if !is_object_id(head) || !RE_HEAD_AT_DATE.is_match(ref_name) || action.contains('\n') {
            return None;
        }
        entries.push(HeadReflogEntry {
            head: head.to_string(),
            action: action.to_string(),
            anchor: checkpoint_reflog_anchor(record),
        });
    }

    let mut start_index = None;
    let mut start_count = 0usize;
    let mut end_index = None;
    let mut end_count = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        if entry.head == from_head && entry.anchor == from_anchor {
            start_index = Some(index);
            start_count += 1;
        }
        if entry.head == to_head && entry.anchor == to_anchor {
            end_index = Some(index);
            end_count += 1;
        }
    }
    if start_count != 1 || end_count != 1 {
        return None;
    }
    let (start, end) = (start_index?, end_index?);
    if start > end {
        let mut slice: Vec<HeadReflogEntry> = entries[end..=start].to_vec();
        slice.reverse();
        Some(slice)
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntegratedTipKind {
    Direct,
    Incoming,
}

struct IntegratedHistoryTip {
    commit: String,
    kind: IntegratedTipKind,
}

fn chunk_argument_groups(groups: &[Vec<String>], max_characters: usize) -> Vec<Vec<String>> {
    let mut chunks = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut length = 0usize;
    for group in groups {
        let group_length: usize = group.iter().map(|arg| arg.encode_utf16().count() + 3).sum();
        if !current.is_empty() && length + group_length > max_characters {
            chunks.push(std::mem::take(&mut current));
            length = 0;
        }
        current.extend(group.iter().cloned());
        length += group_length;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn list_changed_paths(
    cwd: &Path,
    from: &str,
    to: &str,
    project_relative: bool,
) -> Option<HashSet<String>> {
    let relative_flag = if project_relative {
        "--relative"
    } else {
        "--no-relative"
    };
    let out = git(
        cwd,
        OP_CHANGED_PATHS,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            relative_flag,
            from,
            to,
        ],
        None,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let bytes = if out.stdout.len() > DIFF_MAX_OUTPUT_BYTES {
        &out.stdout[..DIFF_MAX_OUTPUT_BYTES]
    } else {
        &out.stdout
    };
    Some(
        String::from_utf8_lossy(bytes)
            .split('\0')
            .filter(|entry| !entry.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn resolve_integrated_history_tips(
    cwd: &Path,
    from: &CheckpointCommitMetadata,
    to: &CheckpointCommitMetadata,
) -> Option<Vec<IntegratedHistoryTip>> {
    let reflog = read_head_reflog(cwd, REFLOG_MAX_ENTRIES + 1)?;
    let entries = checkpoint_head_transitions(&reflog, from, to)?;
    if entries.len() > REFLOG_MAX_ENTRIES {
        return None;
    }

    let mut commits: HashSet<String> = HashSet::new();
    for entry in &entries[1..] {
        if RE_INTEGRATION_ACTION.is_match(&entry.action) {
            commits.insert(entry.head.clone());
        }
    }

    let mut parents_by_commit: HashMap<String, Vec<String>> = HashMap::new();
    let groups: Vec<Vec<String>> = commits.into_iter().map(|commit| vec![commit]).collect();
    for chunk in chunk_argument_groups(&groups, 8_000) {
        let mut argv: Vec<&str> = vec![
            "show",
            "--no-patch",
            "--no-show-signature",
            "--no-notes",
            "--no-decorate",
            "--no-color",
            "--format=%H%x09%P",
        ];
        argv.extend(chunk.iter().map(String::as_str));
        let out = git(cwd, OP_INTEGRATED_TIPS, &argv, None).ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.trim_end().split('\n') {
            if let Some((commit, parent_list)) = line.split_once('\t') {
                if !commit.is_empty() && !parent_list.is_empty() {
                    parents_by_commit.insert(
                        commit.to_string(),
                        parent_list.split(' ').map(str::to_string).collect(),
                    );
                }
            }
        }
    }

    let from_head_oid = from.head.as_deref().unwrap_or_default();
    let mut previous = entries[0].head.clone();
    let mut rebasing = false;
    let mut integration_found = false;
    let mut authored: HashSet<String> = HashSet::new();
    let mut tips: Vec<IntegratedHistoryTip> = Vec::new();
    for entry in &entries[1..] {
        let head = &entry.head;
        let action = &entry.action;
        let parents = parents_by_commit.get(head.as_str());
        let rebase_step = RE_REBASE_STEP
            .captures(action)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str());
        if rebasing {
            if rebase_step == Some("finish") && head == &previous {
                rebasing = false;
            } else if !matches!(rebase_step, Some("pick") | Some("continue"))
                || parents.and_then(|list| list.first()).map(String::as_str)
                    != Some(previous.as_str())
            {
                return None;
            } else {
                authored.insert(head.clone());
            }
        } else if rebase_step == Some("start") {
            if integration_found || authored.contains(head) {
                return None;
            }
            integration_found = true;
            rebasing = true;
            tips.push(IntegratedHistoryTip {
                commit: head.clone(),
                kind: IntegratedTipKind::Incoming,
            });
        } else if head != &previous {
            if RE_CHECKOUT_RESET.is_match(action) || RE_FAST_FORWARD.is_match(action) {
                if !authored.contains(head) && head != from_head_oid {
                    if integration_found {
                        return None;
                    }
                    integration_found = true;
                    tips.push(IntegratedHistoryTip {
                        commit: head.clone(),
                        kind: IntegratedTipKind::Direct,
                    });
                }
            } else if RE_COMMIT_LIKE.is_match(action) {
                if parents.and_then(|list| list.first()).map(String::as_str)
                    != Some(previous.as_str())
                {
                    return None;
                }
                authored.insert(head.clone());
                let incoming_parents: Vec<String> = parents
                    .map(|list| {
                        list.iter()
                            .skip(1)
                            .filter(|commit| !authored.contains(commit.as_str()))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if !incoming_parents.is_empty() {
                    if integration_found || incoming_parents.len() > HISTORY_INTEGRATION_MAX_TIPS {
                        return None;
                    }
                    integration_found = true;
                    for commit in incoming_parents {
                        tips.push(IntegratedHistoryTip {
                            commit,
                            kind: IntegratedTipKind::Incoming,
                        });
                    }
                }
            } else {
                return None;
            }
        }
        previous = head.clone();
    }
    if rebasing { None } else { Some(tips) }
}

fn list_integrated_paths(
    cwd: &Path,
    from_head: &str,
    to_head: &str,
    tip: &IntegratedHistoryTip,
) -> Option<HashSet<String>> {
    let baseline = if tip.kind == IntegratedTipKind::Incoming {
        let bases = git_stdout(
            cwd,
            OP_MERGE_BASE,
            &["merge-base", "--all", from_head, tip.commit.as_str()],
        )?;
        if bases.is_empty() || bases.contains('\n') {
            return None;
        }
        bases
    } else {
        from_head.to_string()
    };
    let mut incoming_paths = list_changed_paths(cwd, &baseline, &tip.commit, false)?;
    let final_differences = if tip.commit == to_head {
        HashSet::new()
    } else {
        list_changed_paths(cwd, &tip.commit, to_head, false)?
    };
    for path in &final_differences {
        incoming_paths.remove(path);
    }
    Some(incoming_paths)
}

struct RawDiffEntry {
    path: String,
    source_mode: String,
    source_object: String,
    status: String,
}

/// Parses `git diff --raw -z --no-renames --no-abbrev` output.
fn parse_raw_diff(stdout: &str) -> Vec<RawDiffEntry> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut entries = Vec::new();
    let mut index = 0usize;
    while index + 1 < fields.len() {
        let meta = fields[index];
        let path = fields[index + 1];
        index += 2;
        if !meta.starts_with(':') || path.is_empty() {
            continue;
        }
        let parts: Vec<&str> = meta[1..].split(' ').collect();
        let (Some(source_mode), Some(source_object), Some(status)) =
            (parts.first(), parts.get(2), parts.get(4))
        else {
            continue;
        };
        let Some(status_char) = status.chars().next() else {
            continue;
        };
        entries.push(RawDiffEntry {
            path: path.to_string(),
            source_mode: (*source_mode).to_string(),
            source_object: (*source_object).to_string(),
            status: status_char.to_string(),
        });
    }
    entries
}

fn build_authored_tree(cwd: &Path, to_oid: &str, integrated: &[&RawDiffEntry]) -> Option<String> {
    let top_level = git_stdout(cwd, OP_AUTHORED_TARGET, &["rev-parse", "--show-toplevel"])?;
    if top_level.is_empty() {
        return None;
    }
    let top = Path::new(&top_level);
    let temp_dir = std::env::temp_dir().join(format!("synara-checkpoint-authored-{}", uuid_v4()));
    std::fs::create_dir_all(&temp_dir).ok()?;
    let temp_index = temp_dir.join("index");

    let result = (|| -> Option<String> {
        let read = git(
            top,
            OP_AUTHORED_TARGET,
            &["read-tree", to_oid],
            Some(&temp_index),
        )
        .ok()?;
        if !read.status.success() {
            return None;
        }
        let removed: Vec<Vec<String>> = integrated
            .iter()
            .filter(|change| change.status == "A")
            .map(|change| vec![change.path.clone()])
            .collect();
        for chunk in chunk_argument_groups(&removed, 8_000) {
            let mut argv: Vec<&str> = vec!["update-index", "--force-remove", "--"];
            argv.extend(chunk.iter().map(String::as_str));
            let out = git(top, OP_AUTHORED_TARGET, &argv, Some(&temp_index)).ok()?;
            if !out.status.success() {
                return None;
            }
        }
        let restored: Vec<Vec<String>> = integrated
            .iter()
            .filter(|change| change.status != "A")
            .map(|change| {
                vec![
                    "--cacheinfo".to_string(),
                    change.source_mode.clone(),
                    change.source_object.clone(),
                    change.path.clone(),
                ]
            })
            .collect();
        for chunk in chunk_argument_groups(&restored, 8_000) {
            let mut argv: Vec<&str> = vec!["update-index", "--add"];
            argv.extend(chunk.iter().map(String::as_str));
            let out = git(top, OP_AUTHORED_TARGET, &argv, Some(&temp_index)).ok()?;
            if !out.status.success() {
                return None;
            }
        }
        let tree = git(top, OP_AUTHORED_TARGET, &["write-tree"], Some(&temp_index)).ok()?;
        if !tree.status.success() {
            return None;
        }
        let tree_oid = String::from_utf8_lossy(&tree.stdout).trim().to_string();
        Some(if tree_oid.is_empty() {
            to_oid.to_string()
        } else {
            tree_oid
        })
    })();

    let _ = std::fs::remove_dir_all(&temp_dir);
    result
}

/// Only filter clean paths whose final content matches proven incoming history.
/// Returns `to_oid` whenever metadata is missing, the reflog cannot be attributed,
/// or the filtered tree cannot be built (matching upstream `keepUnclassifiedDiff`
/// for a non-undo diff).
fn resolve_authored_diff_target(cwd: &Path, from_oid: &str, to_oid: &str) -> String {
    let from = read_checkpoint_metadata(cwd, from_oid);
    let to = read_checkpoint_metadata(cwd, to_oid);
    let (Some(from_head), Some(to_head)) = (from.head.as_deref(), to.head.as_deref()) else {
        return to_oid.to_string();
    };
    if from_head == to_head {
        return to_oid.to_string();
    }
    let Some(tips) = resolve_integrated_history_tips(cwd, &from, &to) else {
        return to_oid.to_string();
    };
    if tips.is_empty() {
        return to_oid.to_string();
    }

    let raw_out = git(
        cwd,
        OP_AUTHORED_TARGET,
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-relative",
            from_oid,
            to_oid,
        ],
        None,
    )
    .ok();
    let Some(raw_out) = raw_out else {
        return to_oid.to_string();
    };
    if !raw_out.status.success() {
        return to_oid.to_string();
    }
    let bytes = if raw_out.stdout.len() > DIFF_MAX_OUTPUT_BYTES {
        &raw_out.stdout[..DIFF_MAX_OUTPUT_BYTES]
    } else {
        &raw_out.stdout
    };
    let changes = parse_raw_diff(&String::from_utf8_lossy(bytes));
    if changes.is_empty() {
        return to_oid.to_string();
    }

    let Some(dirty_at_start) = list_changed_paths(cwd, from_head, from_oid, false) else {
        return to_oid.to_string();
    };
    let Some(dirty_at_end) = list_changed_paths(cwd, to_head, to_oid, false) else {
        return to_oid.to_string();
    };
    let mut integrated_paths: Vec<HashSet<String>> = Vec::with_capacity(tips.len());
    for tip in &tips {
        let Some(paths) = list_integrated_paths(cwd, from_head, to_head, tip) else {
            return to_oid.to_string();
        };
        integrated_paths.push(paths);
    }

    let integrated: Vec<&RawDiffEntry> = changes
        .iter()
        .filter(|change| {
            !dirty_at_start.contains(&change.path)
                && !dirty_at_end.contains(&change.path)
                && integrated_paths
                    .iter()
                    .any(|paths| paths.contains(&change.path))
        })
        .collect();
    if integrated.is_empty() {
        return to_oid.to_string();
    }
    if integrated.len() == changes.len() {
        return from_oid.to_string();
    }
    build_authored_tree(cwd, to_oid, &integrated).unwrap_or_else(|| to_oid.to_string())
}

/// Capture the full worktree state (tracked + untracked, honoring ignore rules)
/// into `reference`. No-op when the ref already exists. Returns the commit id.
fn capture(cwd: &Path, reference: &str) -> Result<Option<String>, WsErr> {
    if let Some(existing) = ref_commit(cwd, reference) {
        return Ok(Some(existing));
    }
    capture_fresh(cwd, reference)
}

fn capture_fresh(cwd: &Path, reference: &str) -> Result<Option<String>, WsErr> {
    if !is_git_repo(cwd) {
        return Ok(None);
    }
    let temp_dir = std::env::temp_dir().join(format!("synara-checkpoint-{}", uuid_v4()));
    std::fs::create_dir_all(&temp_dir).map_err(|e| err(format!("temp dir: {e}")))?;
    let temp_index = temp_dir.join("index");

    let result = (|| -> Result<Option<String>, WsErr> {
        // Seed the throwaway index from the working index to preserve Git's
        // stat cache; fall back to read-tree HEAD when there is no index yet.
        let working_index = git_stdout(cwd, OP_RESOLVE_INDEX, &["rev-parse", "--git-path", "index"])
            .filter(|v| !v.is_empty())
            .map(|v| {
                let p = PathBuf::from(&v);
                if p.is_absolute() { p } else { cwd.join(p) }
            });
        let mut seeded = false;
        if let Some(index_path) = &working_index {
            if index_path.exists() && std::fs::copy(index_path, &temp_index).is_ok() {
                seeded = true;
                // Verify racily-clean entries without discarding the cache.
                let _ = git(
                    cwd,
                    OP_CAPTURE,
                    &["update-index", "--really-refresh"],
                    Some(&temp_index),
                );
            }
        }
        if !seeded && head_commit(cwd).is_some() {
            git(cwd, OP_CAPTURE, &["read-tree", "HEAD"], Some(&temp_index))?;
        }

        let add = git(cwd, OP_CAPTURE, &["add", "-A", "--", "."], Some(&temp_index))?;
        if !add.status.success() {
            return Err(err(format!(
                "git add failed: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            )));
        }
        let tree = git(cwd, OP_CAPTURE, &["write-tree"], Some(&temp_index))?;
        if !tree.status.success() {
            return Err(err("git write-tree failed"));
        }
        let tree_id = String::from_utf8_lossy(&tree.stdout).trim().to_string();

        let head = head_commit(cwd);
        let mut commit_args: Vec<String> = vec![tree_id.clone()];
        if let Some(head_ref) = &head {
            commit_args.push("-p".into());
            commit_args.push(head_ref.clone());
        }
        let message = match &head {
            Some(head_ref) => {
                let reflog_entry = newest_head_reflog_entry(cwd, head_ref);
                let trailer = format_checkpoint_head_trailer(head_ref, reflog_entry.as_deref());
                format!("Synara checkpoint ref={reference}\n\n{trailer}")
            }
            None => format!("Synara checkpoint ref={reference}"),
        };
        let commit_id = {
            let _admission = admit(cwd, OP_CAPTURE, &["commit-tree"])?;
            let commit = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .arg("commit-tree")
                .args(&commit_args)
                .arg("-m")
                .arg(&message)
                .env("GIT_AUTHOR_NAME", "Synara")
                .env("GIT_AUTHOR_EMAIL", "synara@users.noreply.github.com")
                .env("GIT_COMMITTER_NAME", "Synara")
                .env("GIT_COMMITTER_EMAIL", "synara@users.noreply.github.com")
                .output()
                .map_err(|e| err(format!("commit-tree spawn: {e}")))?;
            if !commit.status.success() {
                return Err(err(format!(
                    "commit-tree failed: {}",
                    String::from_utf8_lossy(&commit.stderr).trim()
                )));
            }
            String::from_utf8_lossy(&commit.stdout).trim().to_string()
        };

        let update = git(
            cwd,
            OP_CAPTURE,
            &["update-ref", reference, &commit_id],
            None,
        )?;
        if !update.status.success() {
            return Err(err(format!(
                "update-ref failed: {}",
                String::from_utf8_lossy(&update.stderr).trim()
            )));
        }
        Ok(Some(commit_id))
    })();

    let _ = std::fs::remove_dir_all(&temp_dir);
    result
}

/// Capture the exact pre-turn workspace state under the turn's hidden
/// turn-start ref. An existing baseline is never moved.
pub(crate) fn capture_turn_start_baseline(
    thread_id: &str,
    turn_id: &str,
    root: &Path,
) -> Result<Option<String>, WsErr> {
    if !is_git_repo(root) {
        return Ok(None);
    }
    let reference = ref_for_turn_start(thread_id, turn_id);
    capture(root, &reference)
}

/// Capture a revision-scoped immutable live snapshot for a turn. The revision
/// hash makes each published snapshot addressable independently; repeating the
/// capture for the same revision leaves the first commit untouched.
#[allow(dead_code)]
pub(crate) fn capture_turn_live_snapshot(
    thread_id: &str,
    turn_id: &str,
    revision: &str,
    root: &Path,
) -> Result<Option<String>, WsErr> {
    if !is_git_repo(root) {
        return Ok(None);
    }
    let reference = ref_for_turn_live(thread_id, turn_id, revision);
    capture(root, &reference)
}

#[derive(Clone, Default)]
struct ParsedDiffSection {
    path: String,
    old_path: Option<String>,
    kind: &'static str,
    additions: i64,
    deletions: i64,
    has_git_header: bool,
    saw_old_header: bool,
}

fn decode_diff_quoted_path(value: &str) -> String {
    let trimmed = value.trim_end_matches('\r');
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn diff_marker_path(raw: &str) -> String {
    let value = raw.split('\t').next().unwrap_or(raw).trim_end();
    decode_diff_quoted_path(value)
}

fn read_diff_header_token(input: &str) -> Option<(String, &str)> {
    let trimmed = input.trim_start();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let start = trimmed.len() - rest.len();
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((index, ch)) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some((_, next)) => match next {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    },
                    None => out.push('\\'),
                }
            } else if ch == '"' {
                return Some((out, &trimmed[start + index + ch.len_utf8()..]));
            } else {
                out.push(ch);
            }
        }
        None
    } else {
        let split = trimmed
            .find(char::is_whitespace)
            .unwrap_or(trimmed.len());
        Some((trimmed[..split].to_string(), &trimmed[split..]))
    }
}

fn parse_git_diff_header(rest: &str) -> Option<(String, String)> {
    let (old_raw, remaining) = read_diff_header_token(rest)?;
    let (new_raw, _) = read_diff_header_token(remaining)?;
    let old = old_raw
        .strip_prefix("a/")
        .unwrap_or(old_raw.as_str())
        .to_string();
    let new = new_raw
        .strip_prefix("b/")
        .unwrap_or(new_raw.as_str())
        .to_string();
    Some((old, new))
}

fn diff_range_line_count(range: &str) -> usize {
    let mut parts = range.splitn(2, ',');
    let _start = parts.next();
    parts
        .next()
        .and_then(|count| count.parse::<usize>().ok())
        .unwrap_or(1)
}

fn parse_hunk_counts(header: &str) -> Option<(usize, usize)> {
    let body = header.strip_prefix("@@ ")?;
    let end = body.find(" @@")?;
    let mut ranges = body[..end].split(' ');
    let old = ranges.next()?;
    let new = ranges.next()?;
    Some((
        diff_range_line_count(old.trim_start_matches('-')),
        diff_range_line_count(new.trim_start_matches('+')),
    ))
}

fn flush_diff_section(
    files: &mut BTreeMap<String, (String, i64, i64)>,
    section: &mut Option<ParsedDiffSection>,
) {
    let Some(parsed) = section.take() else {
        return;
    };
    if parsed.path.is_empty() {
        return;
    }
    let entry = files
        .entry(parsed.path)
        .or_insert_with(|| (parsed.kind.to_string(), 0, 0));
    entry.0 = parsed.kind.to_string();
    entry.1 += parsed.additions;
    entry.2 += parsed.deletions;
}

/// Upstream `parseCheckpointFilesFromUnifiedDiff`: summarize each file in a
/// unified diff (with or without Git headers) into checkpoint file stats.
pub(crate) fn parse_unified_diff_files(diff: &str) -> Vec<Value> {
    let normalized = diff.replace("\r\n", "\n");
    let normalized = normalized.trim();
    if normalized.is_empty() {
        return Vec::new();
    }
    let mut files: BTreeMap<String, (String, i64, i64)> = BTreeMap::new();
    let mut section: Option<ParsedDiffSection> = None;
    let mut old_remaining = 0usize;
    let mut new_remaining = 0usize;
    let mut in_hunk = false;
    for line in normalized.split('\n') {
        if in_hunk {
            if old_remaining > 0 || new_remaining > 0 {
                if line.starts_with('+') {
                    if let Some(current) = section.as_mut() {
                        current.additions += 1;
                    }
                    new_remaining = new_remaining.saturating_sub(1);
                    if old_remaining == 0 && new_remaining == 0 {
                        in_hunk = false;
                    }
                    continue;
                }
                if line.starts_with('-') {
                    if let Some(current) = section.as_mut() {
                        current.deletions += 1;
                    }
                    old_remaining = old_remaining.saturating_sub(1);
                    if old_remaining == 0 && new_remaining == 0 {
                        in_hunk = false;
                    }
                    continue;
                }
                if line.starts_with(' ') {
                    old_remaining = old_remaining.saturating_sub(1);
                    new_remaining = new_remaining.saturating_sub(1);
                    if old_remaining == 0 && new_remaining == 0 {
                        in_hunk = false;
                    }
                    continue;
                }
                if line.starts_with('\\') {
                    continue;
                }
                if line.is_empty() && old_remaining > 0 && new_remaining > 0 {
                    old_remaining -= 1;
                    new_remaining -= 1;
                    if old_remaining == 0 && new_remaining == 0 {
                        in_hunk = false;
                    }
                    continue;
                }
                in_hunk = false;
            } else {
                in_hunk = false;
            }
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_diff_section(&mut files, &mut section);
            let mut parsed = ParsedDiffSection {
                has_git_header: true,
                kind: "modified",
                ..Default::default()
            };
            if let Some((old, new)) = parse_git_diff_header(rest) {
                if old != new {
                    parsed.kind = "renamed";
                }
                parsed.path = new;
                parsed.old_path = Some(old);
            }
            section = Some(parsed);
            old_remaining = 0;
            new_remaining = 0;
            continue;
        }
        if line.starts_with("new file mode ") {
            if let Some(current) = section.as_mut() {
                current.kind = "added";
            }
            continue;
        }
        if line.starts_with("deleted file mode ") {
            if let Some(current) = section.as_mut() {
                current.kind = "deleted";
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            let old = diff_marker_path(rest);
            if let Some(current) = section.as_mut() {
                current.old_path = Some(old);
                current.kind = "renamed";
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            let new = diff_marker_path(rest);
            if let Some(current) = section.as_mut() {
                current.path = new;
                current.kind = "renamed";
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            if section
                .as_ref()
                .is_some_and(|current| !current.has_git_header && current.saw_old_header)
            {
                flush_diff_section(&mut files, &mut section);
            }
            let current = section.get_or_insert_with(ParsedDiffSection::default);
            current.old_path = Some(diff_marker_path(rest));
            current.saw_old_header = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let marker_path = diff_marker_path(rest);
            let current = section.get_or_insert_with(ParsedDiffSection::default);
            if !current.has_git_header {
                if current.old_path.as_deref() == Some("/dev/null") {
                    current.kind = "added";
                    current.path = marker_path;
                } else if marker_path == "/dev/null" {
                    current.kind = "deleted";
                    current.path = current.old_path.clone().unwrap_or_default();
                } else if current
                    .old_path
                    .as_deref()
                    .is_some_and(|old| old != marker_path.as_str())
                {
                    current.kind = "renamed";
                    current.path = marker_path;
                } else {
                    current.kind = "modified";
                    current.path = marker_path;
                }
            } else if marker_path == "/dev/null" {
                current.kind = "deleted";
                if current.path.is_empty() {
                    current.path = current.old_path.clone().unwrap_or_default();
                }
            } else if current.path.is_empty() {
                current.path = marker_path;
            }
            continue;
        }
        if line.starts_with("@@ ") {
            if let Some((old_count, new_count)) = parse_hunk_counts(line) {
                old_remaining = old_count;
                new_remaining = new_count;
                in_hunk = old_remaining > 0 || new_remaining > 0;
            }
            continue;
        }
    }
    flush_diff_section(&mut files, &mut section);
    files
        .into_iter()
        .map(|(path, (kind, additions, deletions))| {
            json!({
                "path": path,
                "kind": kind,
                "additions": additions,
                "deletions": deletions,
            })
        })
        .collect()
}

/// Project a live Codex turn diff placeholder onto the turn's checkpoint row:
/// `provider-diff:<eventId>` with status `missing`, parsed file stats, and the
/// turn's stable checkpoint turn count. A real checkpoint is never clobbered.
pub(crate) fn project_provider_diff_placeholder(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    event_id: &str,
    unified_diff: &str,
) -> Result<bool, WsErr> {
    let existing: Option<(Option<i64>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT checkpoint_turn_count, checkpoint_ref, checkpoint_status \
             FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2 \
             ORDER BY rowid DESC LIMIT 1",
            params![thread_id, turn_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| err(format!("provider diff placeholder lookup: {e}")))?;
    let Some((existing_count, existing_ref, _existing_status)) = existing else {
        return Ok(false);
    };
    let existing_ref_text = existing_ref.as_deref().unwrap_or("");
    let existing_provider_placeholder = existing_ref_text.starts_with("provider-diff:");
    if !existing_ref_text.is_empty() && !existing_provider_placeholder {
        return Ok(false);
    }
    let checkpoint_turn_count = match existing_count {
        Some(count) if existing_provider_placeholder => count,
        _ => {
            let max_other: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(checkpoint_turn_count), 0) FROM projection_turns \
                     WHERE thread_id = ?1 AND COALESCE(turn_id, '') <> ?2",
                    params![thread_id, turn_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            max_other + 1
        }
    };
    let files = parse_unified_diff_files(unified_diff);
    let reference = format!("provider-diff:{event_id}");
    let updated = conn
        .execute(
            "UPDATE projection_turns SET checkpoint_turn_count = ?3, checkpoint_ref = ?4, \
             checkpoint_status = 'missing', checkpoint_files_json = ?5 \
             WHERE thread_id = ?1 AND turn_id = ?2",
            params![
                thread_id,
                turn_id,
                checkpoint_turn_count,
                reference,
                json!(files).to_string(),
            ],
        )
        .map_err(|e| err(format!("provider diff placeholder projection: {e}")))?;
    Ok(updated > 0)
}

fn git_command_label(args: &[&str]) -> String {
    format!("git {}", args.join(" "))
}

fn git_command_failed(
    operation: &str,
    cwd: &Path,
    args: &[&str],
    output: &std::process::Output,
) -> WsErr {
    let label = git_command_label(args);
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let detail = if stderr.is_empty() {
        match output.status.code() {
            Some(code) => format!("{label} failed with code {code}."),
            None => format!("{label} failed."),
        }
    } else {
        format!("{label} failed: {stderr}")
    };
    WsErr(
        format!(
            "Git command failed in {operation}: {label} ({}) - {detail}",
            cwd.display()
        ),
        None,
    )
}

fn git_output_exceeded(
    operation: &str,
    cwd: &Path,
    args: &[&str],
    max_output_bytes: usize,
) -> WsErr {
    let label = git_command_label(args);
    WsErr(
        format!(
            "Git command failed in {operation}: {label} ({}) - {label} output exceeded {max_output_bytes} bytes and was truncated.",
            cwd.display()
        ),
        None,
    )
}

fn invariant_error(operation: &str, detail: &str) -> WsErr {
    WsErr(
        format!("Checkpoint invariant violation in {operation}: {detail}"),
        None,
    )
}

/// `git diff` between two resolved commits, bounded like upstream
/// (`CHECKPOINT_DIFF_MAX_OUTPUT_BYTES`).
///
/// The argument list mirrors upstream `diffCheckpoints` so patches keep the
/// same hunk minimization, prefixes, external-diff/textconv isolation, and
/// whitespace-ignore option.
fn diff_commits(
    cwd: &Path,
    from_oid: &str,
    to_oid: &str,
    ignore_whitespace: bool,
) -> Option<String> {
    let mut args: Vec<&str> = vec![
        "diff",
        "--patch",
        "--minimal",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-relative",
    ];
    if ignore_whitespace {
        args.push("--ignore-all-space");
    }
    args.push(from_oid);
    args.push(to_oid);
    let _admission = admit(cwd, OP_DIFF, &args).ok()?;
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(&args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let bytes = if out.stdout.len() > DIFF_MAX_OUTPUT_BYTES {
        &out.stdout[..DIFF_MAX_OUTPUT_BYTES]
    } else {
        &out.stdout
    };
    Some(String::from_utf8_lossy(bytes).to_string())
}

fn diff_commits_bounded(
    cwd: &Path,
    from_oid: &str,
    to_oid: &str,
    ignore_whitespace: bool,
    max_output_bytes: usize,
) -> Result<String, WsErr> {
    let mut args: Vec<&str> = vec![
        "diff",
        "--patch",
        "--minimal",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-relative",
    ];
    if ignore_whitespace {
        args.push("--ignore-all-space");
    }
    args.push(from_oid);
    args.push(to_oid);
    let _admission = admit(cwd, OP_DIFF, &args)?;
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(&args)
        .output()
        .map_err(|e| err(format!("git spawn: {e}")))?;
    if !out.status.success() {
        return Err(git_command_failed(OP_DIFF, cwd, &args, &out));
    }
    if out.stdout.len() > max_output_bytes || out.stderr.len() > max_output_bytes {
        return Err(git_output_exceeded(OP_DIFF, cwd, &args, max_output_bytes));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn diff_provider_patch(
    cwd: &Path,
    from_ref: &str,
    provider_patch: &str,
    ignore_whitespace: bool,
    max_output_bytes: usize,
) -> Result<String, WsErr> {
    let baseline = ref_commit(cwd, from_ref);
    if baseline.is_none() || provider_patch.len() > DIFF_MAX_OUTPUT_BYTES {
        return Err(invariant_error(
            OP_DIFF,
            "Provider patch baseline or size is unavailable.",
        ));
    }
    let Some(baseline) = baseline else {
        unreachable!();
    };
    if provider_patch.is_empty() {
        return Ok(String::new());
    }

    let temp_dir = std::env::temp_dir().join(format!("synara-provider-patch-{}", uuid_v4()));
    if std::fs::create_dir_all(&temp_dir).is_err() {
        return Err(invariant_error(
            OP_DIFF,
            "Could not prepare a private provider patch index.",
        ));
    }
    let temp_index = temp_dir.join("index");
    let patch_path = temp_dir.join("provider.patch");

    let result = (|| -> Result<String, WsErr> {
        if std::fs::write(&patch_path, provider_patch.as_bytes()).is_err() {
            return Err(invariant_error(
                OP_DIFF,
                "Could not prepare a private provider patch index.",
            ));
        }
        let baseline = baseline.as_str();
        let read_args = ["read-tree", baseline];
        let read = git(cwd, OP_DIFF, &read_args, Some(&temp_index))?;
        if !read.status.success() {
            return Err(git_command_failed(OP_DIFF, cwd, &read_args, &read));
        }
        let patch_arg = patch_path.to_string_lossy().into_owned();
        let apply_args = [
            "apply",
            "--cached",
            "--whitespace=nowarn",
            "--",
            patch_arg.as_str(),
        ];
        let apply = git(cwd, OP_DIFF, &apply_args, Some(&temp_index))?;
        if !apply.status.success() {
            return Err(git_command_failed(OP_DIFF, cwd, &apply_args, &apply));
        }
        let mut diff_args: Vec<&str> = vec![
            "diff",
            "--cached",
            "--patch",
            "--minimal",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ];
        if ignore_whitespace {
            diff_args.push("--ignore-all-space");
        }
        diff_args.push(baseline);
        let diff = git(cwd, OP_DIFF, &diff_args, Some(&temp_index))?;
        if !diff.status.success() {
            return Err(git_command_failed(OP_DIFF, cwd, &diff_args, &diff));
        }
        if diff.stdout.len() > max_output_bytes || diff.stderr.len() > max_output_bytes {
            return Err(git_output_exceeded(
                OP_DIFF,
                cwd,
                &diff_args,
                max_output_bytes,
            ));
        }
        Ok(String::from_utf8_lossy(&diff.stdout).into_owned())
    })();

    let _ = std::fs::remove_dir_all(&temp_dir);
    result
}

/// Input for upstream `CheckpointStore.diffCheckpoints` with its optional
/// `providerPatch` and `maxOutputBytes` fields.
pub(crate) struct DiffCheckpointsOptions<'a> {
    pub from_ref: &'a str,
    pub to_ref: &'a str,
    pub ignore_whitespace: bool,
    pub fallback_from_to_head: bool,
    pub provider_patch: Option<&'a str>,
    pub max_output_bytes: Option<usize>,
}

pub(crate) fn diff_checkpoints_input(
    cwd: &Path,
    options: DiffCheckpointsOptions<'_>,
) -> Result<String, WsErr> {
    if let Some(provider_patch) = options.provider_patch {
        return diff_provider_patch(
            cwd,
            options.from_ref,
            provider_patch,
            options.ignore_whitespace,
            options.max_output_bytes.unwrap_or(DIFF_MAX_OUTPUT_BYTES),
        );
    }
    let mut from_oid = ref_commit(cwd, options.from_ref);
    if from_oid.is_none() && options.fallback_from_to_head {
        from_oid = head_commit(cwd);
    }
    let to_oid = ref_commit(cwd, options.to_ref);
    let (Some(from_oid), Some(to_oid)) = (from_oid, to_oid) else {
        return Err(err("Checkpoint ref is unavailable for diff operation."));
    };
    let target = resolve_authored_diff_target(cwd, &from_oid, &to_oid);
    diff_commits_bounded(
        cwd,
        &from_oid,
        &target,
        options.ignore_whitespace,
        options.max_output_bytes.unwrap_or(DIFF_MAX_OUTPUT_BYTES),
    )
}

/// Upstream `CheckpointStore.diffCheckpoints` without `providerPatch`:
/// resolve both refs, optionally fall back to HEAD when `from` is missing,
/// filter history integration out of the target tree, and run the bounded diff.
pub(crate) fn diff_checkpoints(
    cwd: &Path,
    from_ref: &str,
    to_ref: &str,
    ignore_whitespace: bool,
    fallback_from_to_head: bool,
) -> Result<String, WsErr> {
    diff_checkpoints_input(
        cwd,
        DiffCheckpointsOptions {
            from_ref,
            to_ref,
            ignore_whitespace,
            fallback_from_to_head,
            provider_patch: None,
            max_output_bytes: None,
        },
    )
}

/// `git diff` between two refs with upstream `ignoreWhitespace: false` and
/// `fallbackFromToHead: false`. None when either ref is missing; empty output
/// when both resolve to the same tree.
fn diff_refs(cwd: &Path, from_ref: &str, to_ref: &str) -> Option<String> {
    let from_oid = ref_commit(cwd, from_ref)?;
    let to_oid = ref_commit(cwd, to_ref)?;
    let target = resolve_authored_diff_target(cwd, &from_oid, &to_oid);
    diff_commits(cwd, &from_oid, &target, false)
}

/// Names of files differing between two commits, newline-free `-z` parsing.
/// Upstream turnSummary files carry per-file stats; capture them at write
/// time via --numstat + --name-status so readers never re-parse the diff.
///
/// `--no-renames` matches upstream `changedPaths`: a rename is reported as a
/// delete plus an add so the path set is the same one upstream diffs and
/// filters, and partial-path consumers never see a synthetic rename entry.
fn changed_files_between(cwd: &Path, from_oid: &str, to_oid: &str) -> Vec<Value> {
    let stats = git(
        cwd,
        OP_CHANGED_PATHS,
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-relative",
            from_oid,
            to_oid,
        ],
        None,
    )
    .ok();
    let names = git(
        cwd,
        OP_CHANGED_PATHS,
        &[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            "--no-relative",
            from_oid,
            to_oid,
        ],
        None,
    )
    .ok();
    let mut kinds: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Some(o) = names {
        if o.status.success() {
            let parts: Vec<&str> = o
                .stdout
                .split(|b| *b == 0)
                .filter_map(|p| std::str::from_utf8(p).ok())
                .filter(|p| !p.is_empty())
                .collect();
            let mut it = parts.iter();
            while let Some(status) = it.next() {
                if let Some(path) = it.next() {
                    let kind = match status.chars().next() {
                        Some('A') => "added",
                        Some('D') => "deleted",
                        Some('R') => "renamed",
                        _ => "modified",
                    };
                    kinds.insert(path.to_string(), kind.to_string());
                }
            }
        }
    }
    match stats {
        Some(o) if o.status.success() => {
            let mut out = Vec::new();
            // With -z each record is NUL-terminated: `<adds>\t<dels>\t<path>\0`.
            for rec in String::from_utf8_lossy(&o.stdout).split('\0') {
                if rec.is_empty() {
                    continue;
                }
                let mut cols = rec.splitn(3, '\t');
                let (Some(adds), Some(dels), Some(path)) = (cols.next(), cols.next(), cols.next())
                else {
                    continue;
                };
                if path.is_empty() {
                    continue;
                }
                out.push(json!({
                    "path": path,
                    "additions": adds.parse::<i64>().unwrap_or(0),
                    "deletions": dels.parse::<i64>().unwrap_or(0),
                    "kind": kinds.get(path).cloned().unwrap_or_else(|| "modified".to_string()),
                }));
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Changed-file summary for a checkpoint turn: applies the same authored
/// history filter as `diffCheckpoints` so merged-branch files stay out of the
/// stored turn summary.
fn changed_files(cwd: &Path, from_ref: &str, to_ref: &str) -> Vec<Value> {
    let Some(from_oid) = ref_commit(cwd, from_ref) else {
        return Vec::new();
    };
    let Some(to_oid) = ref_commit(cwd, to_ref) else {
        return Vec::new();
    };
    let target = resolve_authored_diff_target(cwd, &from_oid, &to_oid);
    changed_files_between(cwd, &from_oid, &target)
}

fn uuid_v4() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    // macOS clocks are coarse enough that two threads can read the same
    // timestamp; fold in a process-wide counter so ids never collide.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u128;
    let mut v = nanos ^ (pid << 64) ^ (nanos.rotate_left(37) << 13) ^ (seq << 96);
    let mut bytes = v.to_le_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    v = u128::from_le_bytes(bytes);
    let hex = format!("{v:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Latest checkpoint turn count recorded for other turns of the thread.
fn latest_turn_count_excluding(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(checkpoint_turn_count), 0) FROM projection_turns \
         WHERE thread_id = ?1 AND checkpoint_turn_count IS NOT NULL \
           AND COALESCE(turn_id, '') <> ?2",
        params![thread_id, turn_id],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

/// Capture the post-turn checkpoint for `thread_id` in `root` and record it:
/// the hidden ref on `projection_turns`, the changed-file list, and the
/// precomputed diff blobs for `checkpoint_diff_blobs` (turn range and full
/// thread range). Runs synchronously; callers spawn it off the runner thread.
pub(crate) fn capture_turn_checkpoint(thread_id: &str, turn_id: &str, root: PathBuf) {
    let _ = capture_turn_checkpoint_inner(thread_id, turn_id, &root);
}

fn capture_turn_checkpoint_inner(thread_id: &str, turn_id: &str, root: &Path) -> Result<(), WsErr> {
    if !is_git_repo(root) {
        return Ok(());
    }
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    capture_turn_checkpoint_with_conn(&conn, thread_id, turn_id, root)
}

fn capture_turn_checkpoint_with_conn(
    conn: &Connection,
    thread_id: &str,
    turn_id: &str,
    root: &Path,
) -> Result<(), WsErr> {
    if !is_git_repo(root) {
        return Ok(());
    }
    // A real checkpoint is authoritative and not recaptured. A live
    // provider-diff placeholder is replaced by the terminal checkpoint and
    // keeps its reserved checkpoint turn count.
    let existing: Option<(Option<i64>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT checkpoint_turn_count, checkpoint_ref, checkpoint_status \
             FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2 \
             ORDER BY rowid DESC LIMIT 1",
            params![thread_id, turn_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| err(format!("checkpoint lookup: {e}")))?;
    let existing_count = existing.as_ref().and_then(|(count, _, _)| *count);
    let existing_ref = existing
        .as_ref()
        .and_then(|(_, reference, _)| reference.as_deref())
        .unwrap_or("");
    let existing_status = existing
        .as_ref()
        .and_then(|(_, _, status)| status.as_deref());
    let provider_placeholder =
        existing_status == Some("missing") && existing_ref.starts_with("provider-diff:");
    if !existing_ref.is_empty() && !provider_placeholder {
        return Ok(());
    }

    let max_other = latest_turn_count_excluding(conn, thread_id, turn_id);
    let turn_count = if provider_placeholder {
        existing_count.unwrap_or(max_other + 1)
    } else {
        max_other + 1
    };
    let reference = ref_for_turn(thread_id, turn_count);
    // A turn number can be reused after rollback. The projection check
    // above protects completed turns, while a replacement needs a new tree.
    let commit = capture_fresh(root, &reference)?;
    let Some(_commit) = commit else {
        return Ok(());
    };
    crate::projects_search::clear_workspace_index_cache(root);

    // The base state of the thread: the first turn's parent commit. Upstream
    // uses dedicated turn-start refs; the Rust port anchors the full-thread
    // diff at the first checkpoint's parent, which is the same worktree state
    // for threads that began inside Synara.
    let files_json;
    if turn_count == 1 {
        // First checkpoint of the thread: capture the parent state as turn/0
        // when HEAD exists, so the full-thread range has a real anchor.
        let base_ref = ref_for_turn(thread_id, 0);
        if let Some(start) = ref_commit(root, &ref_for_turn_start(thread_id, turn_id)) {
            let args = ["update-ref", &base_ref, &start];
            let out = git(root, OP_CAPTURE, &args, None)?;
            if !out.status.success() {
                return Err(git_command_failed(OP_CAPTURE, root, &args, &out));
            }
        } else if head_commit(root).is_some() {
            let _ = capture_tree_at_head(root, &base_ref);
        }
    }

    let prev_ref = ref_for_turn(thread_id, turn_count - 1);
    let diff = diff_refs(root, &prev_ref, &reference).unwrap_or_default();
    let files = changed_files(root, &prev_ref, &reference);
    files_json = json!(files).to_string();
    let now = crate::todo::iso_now_ms();

    conn.execute(
        "UPDATE projection_turns SET checkpoint_turn_count = ?3, checkpoint_ref = ?4, \
         checkpoint_status = 'ready', checkpoint_files_json = ?5 \
         WHERE thread_id = ?1 AND turn_id = ?2",
        params![thread_id, turn_id, turn_count, reference, files_json],
    )
    .map_err(|e| err(format!("checkpoint projection: {e}")))?;

    let insert_blob = |from: i64, to: i64, diff_text: &str| -> Result<(), WsErr> {
        conn.execute(
            "INSERT OR REPLACE INTO checkpoint_diff_blobs \
             (thread_id, from_turn_count, to_turn_count, diff, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![thread_id, from, to, diff_text, now],
        )
        .map_err(|e| err(format!("diff blob: {e}")))?;
        Ok(())
    };
    insert_blob(turn_count - 1, turn_count, &diff)?;
    if turn_count > 1 {
        // Refresh the full-thread range cheaply: previous full diff plus this
        // turn's diff concatenated is not valid unified-diff arithmetic, so
        // recompute against the base ref when it exists.
        let base_ref = ref_for_turn(thread_id, 0);
        if let Some(full) = diff_refs(root, &base_ref, &reference) {
            insert_blob(0, turn_count, &full)?;
        }
    } else {
        insert_blob(0, turn_count, &diff)?;
    }
    Ok(())
}

/// Capture a ref whose tree is exactly HEAD's tree (the pre-turn base state).
fn capture_tree_at_head(cwd: &Path, reference: &str) -> Result<Option<String>, WsErr> {
    if ref_commit(cwd, reference).is_some() {
        return Ok(ref_commit(cwd, reference));
    }
    let Some(head) = head_commit(cwd) else {
        return Ok(None);
    };
    let tree = git_stdout(
        cwd,
        OP_CAPTURE,
        &["rev-parse", "--verify", "--quiet", "HEAD^{tree}"],
    )
    .filter(|v| !v.is_empty());
    let Some(tree_id) = tree else {
        return Ok(None);
    };
    let reflog_entry = newest_head_reflog_entry(cwd, &head);
    let trailer = format_checkpoint_head_trailer(&head, reflog_entry.as_deref());
    let message = format!("Synara checkpoint base\n\n{trailer}");
    let commit_id = {
        let _admission = admit(cwd, OP_CAPTURE, &["commit-tree"])?;
        let commit = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["commit-tree", &tree_id, "-p", &head, "-m", &message])
            .env("GIT_AUTHOR_NAME", "Synara")
            .env("GIT_AUTHOR_EMAIL", "synara@users.noreply.github.com")
            .env("GIT_COMMITTER_NAME", "Synara")
            .env("GIT_COMMITTER_EMAIL", "synara@users.noreply.github.com")
            .output()
            .map_err(|e| err(format!("commit-tree spawn: {e}")))?;
        if !commit.status.success() {
            return Ok(None);
        }
        String::from_utf8_lossy(&commit.stdout).trim().to_string()
    };
    let update = git(
        cwd,
        OP_CAPTURE,
        &["update-ref", reference, &commit_id],
        None,
    )?;
    if !update.status.success() {
        return Ok(None);
    }
    Ok(Some(commit_id))
}

/// Spawn the capture off the caller thread; capture cost scales with
/// worktree size and must not block provider turn teardown.
pub(crate) fn spawn_capture(thread_id: String, turn_id: String, root: PathBuf) {
    std::thread::spawn(move || {
        capture_turn_checkpoint(&thread_id, &turn_id, root);
    });
}

/// Restore the worktree to the checkpoint recorded for `turn_count`, then
/// report completion through the internal command channel so the projection
/// lifecycle matches upstream (`checkpoint.revert.succeeded` /
/// `.failed` activities). Runs off the caller thread.
pub(crate) fn spawn_revert(thread_id: String, turn_count: i64, root: PathBuf, request: String, scope: String) {
    std::thread::spawn(move || {
        let now = crate::todo::iso_now_ms();
        let mut command = serde_json::Map::new();
        command.insert("type".into(), json!("thread.revert.complete"));
        command.insert(
            "commandId".into(),
            json!(format!("revert-complete:{request}")),
        );
        command.insert("threadId".into(), json!(thread_id));
        command.insert("createdAt".into(), json!(now));
        command.insert("turnCount".into(), json!(turn_count));
        command.insert("scope".into(), json!(scope));
        let completion = revert_inner(&thread_id, turn_count, &root, || crate::orchestration_engine::handle(
            "orchestration.dispatchCommand",
            &serde_json::Value::Object(command),
        ).map(|_| ()));
        crate::projects_search::clear_workspace_index_cache(&root);
        if let Err(e) = completion {
                let mut fail = serde_json::Map::new();
                fail.insert("type".into(), json!("thread.activity.append"));
                fail.insert(
                    "commandId".into(),
                    json!(format!("revert-failed:{request}")),
                );
                fail.insert("threadId".into(), json!(thread_id.clone()));
                fail.insert("createdAt".into(), json!(crate::todo::iso_now_ms()));
                fail.insert(
                    "activity".into(),
                    json!({
                        "id": uuid_v4(),
                        "tone": "error",
                        "kind": "checkpoint.revert.failed",
                        "summary": "Checkpoint revert failed",
                        "payload": {"turnCount": turn_count, "error": e.0},
                        "turnId": null,
                        "createdAt": crate::todo::iso_now_ms(),
                    }),
                );
                let _ = crate::orchestration_engine::handle(
                    "orchestration.dispatchCommand",
                    &serde_json::Value::Object(fail),
                );
        }
    });
}

/// Restore the worktree and index to the checkpoint commit, mirroring
/// upstream `restoreCheckpoint` step for step:
///
/// 1. `git restore --source <commit> --worktree --staged -- .`
/// 2. `git clean -fd -- .`
/// 3. `git reset --quiet -- .` when HEAD exists
///
/// Restoring both index and worktree from the checkpoint tree, then resetting
/// the index to HEAD, leaves the checkpoint content in the worktree as an
/// ordinary unstaged change instead of a staged one. `clean -fd` deliberately
/// omits `-x`, so ignored files survive; `restore` does not delete untracked
/// files, so `clean` is what removes them. Returns `Ok(false)` when the ref
/// does not resolve, matching upstream's false return for a missing ref.
/// When `fallback_to_head` is true, a missing checkpoint ref resolves to HEAD
/// like upstream edit-replay turn-zero restore.
fn restore_checkpoint(cwd: &Path, reference: &str, fallback_to_head: bool) -> Result<bool, WsErr> {
    let mut commit = ref_commit(cwd, reference);
    if commit.is_none() && fallback_to_head {
        commit = head_commit(cwd);
    }
    let Some(commit) = commit else {
        return Ok(false);
    };

    let restore_args = [
        "restore",
        "--source",
        commit.as_str(),
        "--worktree",
        "--staged",
        "--",
        ".",
    ];
    let restore = {
        let _admission = admit(cwd, OP_RESTORE, &restore_args)?;
        Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(restore_args)
            .output()
            .map_err(|e| err(format!("git restore spawn: {e}")))?
    };
    if !restore.status.success() {
        return Err(err(format!(
            "git restore failed: {}",
            String::from_utf8_lossy(&restore.stderr).trim()
        )));
    }

    let clean_args = ["clean", "-fd", "--", "."];
    let clean = {
        let _admission = admit(cwd, OP_RESTORE, &clean_args)?;
        Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(clean_args)
            .output()
            .map_err(|e| err(format!("git clean spawn: {e}")))?
    };
    if !clean.status.success() {
        return Err(err(format!(
            "git clean failed: {}",
            String::from_utf8_lossy(&clean.stderr).trim()
        )));
    }

    if head_commit(cwd).is_some() {
        let reset_args = ["reset", "--quiet", "--", "."];
        let reset = {
            let _admission = admit(cwd, OP_RESTORE, &reset_args)?;
            Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(reset_args)
                .output()
                .map_err(|e| err(format!("git reset spawn: {e}")))?
        };
        if !reset.status.success() {
            return Err(err(format!(
                "git reset failed: {}",
                String::from_utf8_lossy(&reset.stderr).trim()
            )));
        }
    }
    Ok(true)
}

/// Editing only undoes the selected turn's patch. Git refuses a conflicting
/// patch atomically and leaves unrelated workspace changes and staging alone.
pub(crate) struct EditPatch {
    root: PathBuf,
    bytes: Vec<u8>,
}

impl EditPatch {
pub(crate) fn prepare(root: PathBuf, thread: &str, turn: &str, count: i64) -> Result<Option<Self>, WsErr> {
    let start = ref_for_turn_start(thread, turn);
    let end = ref_for_turn(thread, count);
    // Older threads have only numbered checkpoints.
    let start = if ref_commit(&root, &start).is_some() { start } else { ref_for_turn(thread, count - 1) };
    if ref_commit(&root, &start).is_none() || ref_commit(&root, &end).is_none() {
        return Err(err("Missing workspace checkpoint for this edit."));
    }
    let args = ["diff", "--no-ext-diff", "--no-textconv", "--binary", "--full-index", &end, &start, "--", "."];
    let patch = git(&root, OP_DIFF, &args, None)?;
    if !patch.status.success() {
        return Err(git_command_failed(OP_DIFF, &root, &args, &patch));
    }
    if patch.stdout.is_empty() {
        return Ok(None);
    }
    Ok(Some(Self {root, bytes:patch.stdout}))
}

pub(crate) fn apply(&self, reverse: bool) -> Result<(), WsErr> {
    use std::io::Write;
    use std::process::Stdio;
    let root = &self.root;
    let mut args = vec!["apply", "--whitespace=nowarn"];
    if reverse { args.push("--reverse"); }
    args.push("-");
    let _admission = admit(root, OP_RESTORE, &args)?;
    let mut child = Command::new("git").arg("-C").arg(root).args(&args)
        .stdin(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| err(e.to_string()))?;
    let mut input = child.stdin.take().ok_or_else(|| err("Missing git apply input."))?;
    let (written, out) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || input.write_all(&self.bytes));
        let out = child.wait_with_output();
        (writer.join(), out)
    });
    let out = out.map_err(|e| err(e.to_string()))?;
    if !out.status.success() {
        return Err(git_command_failed(OP_RESTORE, root, &args, &out));
    }
    written.map_err(|_|err("git apply input failed"))?.map_err(|e| err(e.to_string()))?;
    crate::projects_search::clear_workspace_index_cache(root);
    Ok(())
}
}

fn revert_inner(thread_id: &str, turn_count: i64, root: &Path, complete: impl FnOnce() -> Result<(), WsErr>) -> Result<(), WsErr> {
    let reference = ref_for_turn(thread_id, turn_count);
    if ref_commit(root, &reference).is_none() {
        return Err(err(format!("checkpoint ref {reference} not found")));
    }
    // Rescue snapshot of the pre-revert worktree, mirroring upstream
    // revert-rescue refs: if the restore itself fails midway, the user's
    // pre-revert state is recoverable from the hidden ref.
    let rescue = format!(
        "{REFS_PREFIX}/{}/revert-rescue/{}",
        thread_token(thread_id),
        uuid_v4()
    );
    let index = git_stdout(root, OP_CAPTURE, &["write-tree"])
        .ok_or_else(|| err("Unable to save the pre-revert index."))?;
    capture(root, &rescue)?.ok_or_else(|| err("Unable to save pre-revert workspace."))?;
    let failure = match restore_checkpoint(root, &reference, false) {
        Ok(false) => return Err(err(format!("checkpoint ref {reference} not found"))),
        Ok(true) => complete(),
        Err(error) => Err(error),
    };
    if let Err(error) = failure {
        let recovered = restore_checkpoint(root, &rescue, false).unwrap_or(false)
            && git(root, OP_RESTORE, &["read-tree", &index], None).is_ok_and(|out| out.status.success());
        if !recovered {
            return Err(err(format!("{} Recovery incomplete. Workspace saved at {rescue}, index tree {index}.", error.0)));
        }
        return Err(error);
    }
    // Keep the rescue ref so a user can still recover local changes.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn temp_repo() -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("synara-ckpt-test-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-q"]);
        run_git(&dir, &["config", "user.email", "test@test"]);
        run_git(&dir, &["config", "user.name", "Test"]);
        // Keep fixture blobs byte-identical across Windows/macOS/Linux so
        // restore assertions do not depend on the host's autocrlf default.
        run_git(&dir, &["config", "core.autocrlf", "false"]);
        std::fs::write(dir.join("a.txt"), "one").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "init"]);
        dir
    }

    #[test]
    fn failed_conversation_revert_restores_staging_and_untracked_files() {
        let dir = temp_repo();
        capture(&dir, &ref_for_turn("chat", 1)).unwrap().unwrap();
        std::fs::write(dir.join("a.txt"), "staged").unwrap();
        run_git(&dir, &["add", "a.txt"]);
        std::fs::write(dir.join("a.txt"), "working").unwrap();
        std::fs::write(dir.join("notes"), "untracked").unwrap();
        let error = revert_inner("chat", 1, &dir, || {
            assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one");
            Err(err("projection failed"))
        }).unwrap_err();
        assert_eq!(error.0,"projection failed");
        assert_eq!(git_capture(&dir, &["show",":a.txt"]), "staged");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "working");
        assert_eq!(std::fs::read_to_string(dir.join("notes")).unwrap(), "untracked");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn edit_undo_preserves_unrelated_edits_and_refuses_conflicts() {
        let dir = temp_repo();
        capture_turn_start_baseline("chat", "turn", &dir).unwrap().unwrap();
        assert!(EditPatch::prepare(dir.clone(), "chat", "turn", 1).is_err());
        std::fs::write(dir.join("a.txt"), "provider").unwrap();
        std::fs::write(dir.join("b.txt"), "new file").unwrap();
        capture(&dir, &ref_for_turn("chat", 1)).unwrap().unwrap();
        let patch = EditPatch::prepare(dir.clone(), "chat", "turn", 1).unwrap().unwrap();
        std::fs::write(dir.join("notes"), "local").unwrap();
        run_git(&dir, &["add", "notes"]);
        patch.apply(false).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one");
        assert!(!dir.join("b.txt").exists());
        assert_eq!(git_capture(&dir, &["show",":notes"]), "local");
        patch.apply(true).unwrap();
        std::fs::write(dir.join("a.txt"), "conflict").unwrap();
        assert!(patch.apply(false).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "conflict");
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "new file");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capture_records_hidden_ref_with_worktree_state() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "modified").unwrap();
        std::fs::write(dir.join("new.txt"), "untracked").unwrap();
        let reference = "refs/synara/checkpoints/test/turn/1";
        let commit = capture(&dir, reference).unwrap().expect("captured");
        assert_eq!(
            ref_commit(&dir, reference).as_deref(),
            Some(commit.as_str())
        );
        // The checkpoint tree carries the edit and the untracked file.
        let tree_listing =
            git_stdout(&dir, OP_TEST, &["ls-tree", "-r", "--name-only", reference]).unwrap();
        assert!(tree_listing.contains("a.txt"));
        assert!(tree_listing.contains("new.txt"));
        let content = git_stdout(&dir, OP_TEST, &["show", &format!("{reference}:a.txt")]).unwrap();
        assert_eq!(content, "modified");
        // Capture is idempotent.
        let again = capture(&dir, reference).unwrap().unwrap();
        assert_eq!(again, commit);
        // The user's index and HEAD are untouched.
        assert!(head_commit(&dir).as_deref() != Some(commit.as_str()));
        let status = git_stdout(&dir, OP_TEST, &["status", "--porcelain"]).unwrap();
        assert!(status.contains("new.txt") || status.contains("a.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_refs_reports_changes_between_captures() {
        let dir = temp_repo();
        capture(&dir, "refs/synara/checkpoints/t/turn/0").unwrap();
        std::fs::write(dir.join("a.txt"), "two").unwrap();
        capture(&dir, "refs/synara/checkpoints/t/turn/1").unwrap();
        let diff = diff_refs(
            &dir,
            "refs/synara/checkpoints/t/turn/0",
            "refs/synara/checkpoints/t/turn/1",
        )
        .unwrap();
        assert!(diff.contains("a.txt"), "diff missing a.txt: {diff}");
        assert!(diff.contains("+two"));
        let files = changed_files(
            &dir,
            "refs/synara/checkpoints/t/turn/0",
            "refs/synara/checkpoints/t/turn/1",
        );
        assert_eq!(files[0].get("path").and_then(Value::as_str), Some("a.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changed_files_reports_add_modify_delete_and_rename_as_delete_plus_add() {
        let dir = temp_repo();
        std::fs::write(dir.join("b.txt"), "bee\n").unwrap();
        std::fs::write(dir.join("d.txt"), "dee\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "fixture"]);

        let base = "refs/synara/checkpoints/t/base";
        let tip = "refs/synara/checkpoints/t/tip";
        capture(&dir, base).unwrap();

        std::fs::write(dir.join("a.txt"), "one changed\n").unwrap();
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        std::fs::write(dir.join("c.txt"), "new file\n").unwrap();
        run_git(&dir, &["mv", "d.txt", "e.txt"]);

        capture(&dir, tip).unwrap();

        let files = changed_files(&dir, base, tip);
        let kinds: std::collections::HashMap<String, String> = files
            .iter()
            .map(|file| {
                (
                    file.get("path")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    file.get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect();
        assert_eq!(kinds.get("a.txt").map(String::as_str), Some("modified"));
        assert_eq!(kinds.get("b.txt").map(String::as_str), Some("deleted"));
        assert_eq!(kinds.get("c.txt").map(String::as_str), Some("added"));
        // Upstream `changedPaths` passes --no-renames, so a rename surfaces as
        // a delete plus an add instead of one synthetic "renamed" entry.
        assert_eq!(kinds.get("d.txt").map(String::as_str), Some("deleted"));
        assert_eq!(kinds.get("e.txt").map(String::as_str), Some("added"));
        assert!(!kinds.values().any(|kind| kind == "renamed"));

        let diff = diff_refs(&dir, base, tip).unwrap();
        assert!(diff.contains("diff --git a/a.txt b/a.txt"), "{diff}");
        assert!(diff.contains("+one changed"), "{diff}");
        assert!(diff.contains("deleted file mode"), "{diff}");
        assert!(diff.contains("new file mode"), "{diff}");
        // `diffCheckpoints` leaves Git's default rename detection enabled, so
        // the patch shows the rename while the changed-path set above (like
        // upstream `changedPaths`) reports delete + add.
        assert!(diff.contains("rename from d.txt"), "{diff}");
        assert!(diff.contains("rename to e.txt"), "{diff}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_checkpoint_matches_upstream_restore_clean_reset() {
        let dir = temp_repo();
        std::fs::write(dir.join(".gitignore"), "ignored.log\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "ignore"]);
        std::fs::write(dir.join("a.txt"), "checkpoint\n").unwrap();
        let reference = "refs/synara/checkpoints/t/turn/1";
        capture(&dir, reference).unwrap();

        assert!(
            !restore_checkpoint(&dir, "refs/synara/checkpoints/t/missing", false).unwrap(),
            "missing ref must report false without touching the worktree"
        );

        // Drift after the checkpoint: edit, tracked delete, untracked file,
        // staged addition, and an ignored file that clean must preserve.
        std::fs::write(dir.join("a.txt"), "drift\n").unwrap();
        std::fs::remove_file(dir.join(".gitignore")).unwrap();
        std::fs::write(dir.join("untracked.txt"), "temp\n").unwrap();
        std::fs::write(dir.join("staged.txt"), "staged\n").unwrap();
        run_git(&dir, &["add", "staged.txt"]);
        std::fs::write(dir.join("ignored.log"), "keep me\n").unwrap();

        assert!(restore_checkpoint(&dir, reference, false).unwrap());

        // Worktree returns to the checkpoint tree, including tracked deletes.
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "checkpoint\n"
        );
        assert!(dir.join(".gitignore").exists(), "tracked delete restored");
        // Untracked and staged-only files are cleaned; ignored files stay.
        assert!(!dir.join("untracked.txt").exists());
        assert!(!dir.join("staged.txt").exists());
        assert!(dir.join("ignored.log").exists(), "ignored file preserved");
        // `reset --quiet -- .` leaves the index matching HEAD, so the
        // checkpoint content shows up as an unstaged change instead of a
        // staged one (the read-tree approximation staged it).
        let staged = git_stdout(&dir, OP_TEST, &["diff", "--cached", "--name-only"]).unwrap();
        assert!(staged.is_empty(), "index should match HEAD, got {staged:?}");
        let unstaged = git_stdout(&dir, OP_TEST, &["diff", "--name-only"]).unwrap();
        assert_eq!(unstaged, "a.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn purge_ref_selection_and_deletion_preserve_foreign_refs() {
        let dir = temp_repo();
        let thread = "thread-purge";
        let other = "thread-other";
        let turn_ref = ref_for_turn(thread, 1);
        let turn_start_ref = ref_for_turn_start(thread, "turn-1");
        let message_ref = ref_for_message_start(thread, "message-1");
        let live_ref = ref_for_turn_live(thread, "turn-1", "rev-1");
        let other_ref = ref_for_turn(other, 1);
        for reference in [
            &turn_ref,
            &turn_start_ref,
            &message_ref,
            &live_ref,
            &other_ref,
        ] {
            capture(&dir, reference).unwrap().expect("captured");
        }
        let foreign_persisted = ref_for_turn(other, 2);
        let turn_rows = vec![
            (Some("turn-1".to_string()), Some(turn_ref.clone())),
            (None, Some(foreign_persisted.clone())),
            (Some("turn-2".to_string()), None),
        ];
        let message_rows = vec![Some("message-1".to_string()), None];
        let refs = checkpoint_refs_for_thread_purge(thread, &turn_rows, &message_rows);
        assert!(refs.contains(&turn_ref));
        assert!(refs.contains(&turn_start_ref));
        assert!(refs.contains(&ref_for_turn_start(thread, "turn-2")));
        assert!(refs.contains(&message_ref));
        assert!(!refs.contains(&foreign_persisted));
        assert!(
            !refs.contains(&live_ref),
            "turn-live captures are enumerated at deletion time, not from projection rows"
        );

        delete_checkpoint_refs_for_thread_purge(&dir, thread, &refs).unwrap();
        assert!(ref_commit(&dir, &turn_ref).is_none());
        assert!(ref_commit(&dir, &turn_start_ref).is_none());
        assert!(ref_commit(&dir, &message_ref).is_none());
        assert!(
            ref_commit(&dir, &live_ref).is_none(),
            "interrupted/unpublished turn-live refs are cleaned up"
        );
        assert!(
            ref_commit(&dir, &other_ref).is_some(),
            "another thread's refs survive"
        );
        // Missing refs are tolerated on replay.
        delete_checkpoint_refs_for_thread_purge(&dir, thread, &refs).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_tree_at_head_mirrors_head() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "dirty").unwrap();
        let reference = "refs/synara/checkpoints/t/turn/0";
        capture_tree_at_head(&dir, reference).unwrap();
        let content = git_stdout(&dir, OP_TEST, &["show", &format!("{reference}:a.txt")]).unwrap();
        assert_eq!(
            content, "one",
            "base ref must mirror HEAD, not the dirty worktree"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn whitespace_only_change_is_hidden_only_with_ignore_whitespace() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "alpha beta\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "ws base"]);
        let base = "refs/synara/checkpoints/t/ws-base";
        let tip = "refs/synara/checkpoints/t/ws-tip";
        let base_commit = capture(&dir, base).unwrap().unwrap();
        let metadata = read_checkpoint_metadata(&dir, &base_commit);
        assert_eq!(metadata.head, head_commit(&dir));
        assert!(metadata.reflog_anchor.is_some());

        std::fs::write(dir.join("a.txt"), "alpha    beta\n").unwrap();
        capture(&dir, tip).unwrap();

        let sensitive = diff_checkpoints(&dir, base, tip, false, false).unwrap();
        assert!(sensitive.contains("+alpha    beta"), "{sensitive}");

        let ignored = diff_checkpoints(&dir, base, tip, true, false).unwrap();
        assert!(
            !ignored.contains("a.txt"),
            "ignoreWhitespace must omit whitespace-only changes: {ignored}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_falls_back_missing_from_ref_to_head() {
        let dir = temp_repo();
        let tip = "refs/synara/checkpoints/t/tip";
        std::fs::write(dir.join("a.txt"), "two").unwrap();
        capture(&dir, tip).unwrap();
        let missing = "refs/synara/checkpoints/t/missing";

        assert!(
            diff_checkpoints(&dir, missing, tip, false, false).is_err(),
            "missing from ref must fail without fallback"
        );
        let fallback = diff_checkpoints(&dir, missing, tip, false, true).unwrap();
        assert!(fallback.contains("-one"), "{fallback}");
        assert!(fallback.contains("+two"), "{fallback}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_falls_back_to_head_when_checkpoint_ref_is_missing() {
        let dir = temp_repo();
        let missing = "refs/synara/checkpoints/t/missing";
        std::fs::write(dir.join("a.txt"), "drift").unwrap();
        std::fs::write(dir.join("untracked.txt"), "temp").unwrap();

        assert!(!restore_checkpoint(&dir, missing, false).unwrap());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "drift");
        assert!(dir.join("untracked.txt").exists());

        assert!(restore_checkpoint(&dir, missing, true).unwrap());
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one");
        assert!(!dir.join("untracked.txt").exists());
        let unstaged = git_stdout(&dir, OP_TEST, &["diff", "--name-only"]).unwrap();
        assert!(
            unstaged.is_empty(),
            "HEAD fallback leaves the worktree matching HEAD, got {unstaged:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn authored_diff_filters_merged_branch_but_legacy_checkpoints_keep_full_diff() {
        let dir = temp_repo();
        let main_branch =
            git_stdout(&dir, OP_TEST, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        run_git(&dir, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.join("feature.txt"), "feature\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "Feature work"]);
        run_git(&dir, &["checkout", "-q", main_branch.as_str()]);
        std::fs::write(dir.join("README.md"), "readme\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "Main work"]);
        run_git(&dir, &["checkout", "-q", "feature"]);

        let from_ref = "refs/synara/checkpoints/t/turn/1";
        let to_ref = "refs/synara/checkpoints/t/turn/2";
        capture(&dir, from_ref).unwrap();
        run_git(&dir, &["merge", main_branch.as_str(), "--no-edit"]);
        std::fs::write(dir.join("a.txt"), "authored\n").unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "Authored work"]);
        capture(&dir, to_ref).unwrap();

        let diff = diff_checkpoints(&dir, from_ref, to_ref, false, false).unwrap();
        assert!(diff.contains("a.txt"), "{diff}");
        assert!(diff.contains("+authored"), "{diff}");
        assert!(
            !diff.contains("README.md"),
            "merged branch paths must be filtered out: {diff}"
        );
        let files = changed_files(&dir, from_ref, to_ref);
        let paths: HashSet<&str> = files
            .iter()
            .filter_map(|file| file.get("path").and_then(Value::as_str))
            .collect();
        assert!(paths.contains("a.txt"), "{paths:?}");
        assert!(!paths.contains("README.md"), "{paths:?}");

        // Legacy checkpoints without a recorded HEAD keep the full diff.
        let legacy_tree = git_stdout(
            &dir,
            OP_TEST,
            &["rev-parse", &format!("{from_ref}^{{tree}}")],
        )
        .unwrap();
        let legacy_commit = git_stdout(
            &dir,
            OP_TEST,
            &["commit-tree", &legacy_tree, "-m", "legacy checkpoint"],
        )
        .unwrap();
        run_git(&dir, &["update-ref", from_ref, &legacy_commit]);
        let legacy_diff = diff_checkpoints(&dir, from_ref, to_ref, false, false).unwrap();
        assert!(
            legacy_diff.contains("README.md"),
            "legacy checkpoint must keep the full diff: {legacy_diff}"
        );
        let legacy_files = changed_files(&dir, from_ref, to_ref);
        assert!(
            legacy_files
                .iter()
                .any(|file| file.get("path").and_then(Value::as_str) == Some("README.md")),
            "legacy changed-file summary must keep the full path set: {legacy_files:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_queues_on_checkpoint_admission_while_reads_stay_free() {
        use crate::git_command_admission::{
            GIT_CHECKPOINT_COMMAND_PERMITS, AdmissionClassKind,
        };
        let dir = temp_repo();
        let cwd = dir.to_string_lossy().to_string();
        // Saturate the checkpoint class only. Read-class permits remain available.
        let held: Vec<_> = (0..GIT_CHECKPOINT_COMMAND_PERMITS)
            .map(|_| {
                crate::git_command_admission::acquire(
                    "CheckpointStore.test",
                    &cwd,
                    &["status"],
                    false,
                )
                .unwrap()
            })
            .collect();
        // A read command is still admitted while checkpoint capacity is full.
        let _read_probe = crate::git_command_admission::acquire(
            "GitCore.testRead",
            &cwd,
            &["status", "--porcelain"],
            false,
        )
        .unwrap();

        let reference = "refs/synara/checkpoints/t/admission";
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_dir = dir.clone();
        let handle = std::thread::spawn(move || {
            let result = capture(&thread_dir, reference);
            let _ = tx.send(result.is_ok());
        });

        // The capture's first git probe must queue behind the held checkpoint
        // permits rather than borrowing the free read class.
        let deadline = Instant::now() + Duration::from_secs(5);
        while crate::git_command_admission::global_snapshot(AdmissionClassKind::Checkpoint).1 == 0
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            crate::git_command_admission::global_snapshot(AdmissionClassKind::Checkpoint).1 >= 1,
            "capture did not enter the checkpoint admission queue"
        );
        assert!(
            rx.try_recv().is_err(),
            "capture must not complete while checkpoint permits are held"
        );

        drop(held);
        assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap());
        handle.join().unwrap();
        assert!(ref_commit(&dir, reference).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn git_capture(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn provider_options<'a>(
        from_ref: &'a str,
        patch: Option<&'a str>,
        ignore_whitespace: bool,
        max_output_bytes: Option<usize>,
    ) -> DiffCheckpointsOptions<'a> {
        DiffCheckpointsOptions {
            from_ref,
            to_ref: "provider-diff:test",
            ignore_whitespace,
            fallback_from_to_head: false,
            provider_patch: patch,
            max_output_bytes,
        }
    }

    #[test]
    fn provider_patch_reconstructs_from_baseline_in_private_index() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "before\n").unwrap();
        std::fs::write(dir.join("ws.txt"), "hello world\n").unwrap();
        std::fs::write(dir.join("crlf.txt"), "windows\r\n").unwrap();
        std::fs::write(dir.join("delete.txt"), "delete me\n").unwrap();
        std::fs::write(dir.join("no-newline.txt"), "before").unwrap();
        std::fs::write(dir.join("binary.dat"), [0u8, 1, 2]).unwrap();
        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-q", "-m", "Captured baseline"]);
        let baseline = "refs/synara/checkpoints/raw/turn-start/exact";
        run_git(&dir, &["update-ref", baseline, "HEAD"]);

        std::fs::write(dir.join("a.txt"), "after\n").unwrap();
        std::fs::write(dir.join("ws.txt"), "hello    world\n").unwrap();
        std::fs::write(dir.join("crlf.txt"), "windows \t\r\n").unwrap();
        std::fs::write(dir.join("no-newline.txt"), "after").unwrap();
        std::fs::remove_file(dir.join("delete.txt")).unwrap();
        std::fs::write(dir.join("unicode-π.txt"), "added\n").unwrap();
        std::fs::write(dir.join("binary.dat"), [0u8, 3, 2]).unwrap();
        run_git(&dir, &["add", "."]);
        let provider_patch = git_capture(
            &dir,
            &["diff", "--cached", "--binary", "--full-index", baseline],
        );

        // Real staged/working content can diverge after the selected event.
        std::fs::write(dir.join("a.txt"), "another session\n").unwrap();
        std::fs::write(dir.join("peer.txt"), "unrelated staged work\n").unwrap();
        run_git(&dir, &["add", "a.txt", "peer.txt"]);
        let index_before = std::fs::read(dir.join(".git").join("index")).unwrap();
        let refs_before = git_capture(&dir, &["for-each-ref", "--format=%(refname)"]);

        for ignore_whitespace in [false, true] {
            let patch = diff_checkpoints_input(
                &dir,
                provider_options(baseline, Some(&provider_patch), ignore_whitespace, None),
            )
            .unwrap();
            assert!(patch.contains("+after"), "{patch}");
            assert!(patch.contains("delete.txt"), "{patch}");
            assert!(patch.contains("new file mode 100644"), "{patch}");
            assert!(patch.contains("+added"), "{patch}");
            assert!(patch.contains("binary.dat"), "{patch}");
            assert!(patch.contains("No newline at end of file"), "{patch}");
            for file in ["ws.txt", "crlf.txt"] {
                assert_eq!(
                    patch.contains(file),
                    !ignore_whitespace,
                    "file {file} ignore_whitespace={ignore_whitespace}: {patch}"
                );
            }
            assert!(!patch.contains("another session"), "{patch}");
            assert!(!patch.contains("peer.txt"), "{patch}");
        }

        assert_eq!(
            std::fs::read(dir.join(".git").join("index")).unwrap(),
            index_before,
            "provider patch reconstruction must not touch the user's index"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "another session\n"
        );
        assert!(dir.join("peer.txt").exists());
        assert_eq!(
            git_capture(&dir, &["for-each-ref", "--format=%(refname)"]),
            refs_before,
            "provider patch reconstruction must not create or move refs"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_patch_empty_and_missing_baseline() {
        let dir = temp_repo();
        let baseline = "refs/synara/checkpoints/raw/turn-start/exact";
        run_git(&dir, &["update-ref", baseline, "HEAD"]);

        let empty = diff_checkpoints_input(
            &dir,
            provider_options(baseline, Some(""), false, None),
        )
        .unwrap();
        assert_eq!(empty, "");

        let missing = diff_checkpoints_input(
            &dir,
            provider_options(
                "refs/synara/checkpoints/raw/missing",
                Some(""),
                false,
                None,
            ),
        )
        .unwrap_err();
        assert!(
            missing.0.contains(
                "Checkpoint invariant violation in CheckpointStore.diffCheckpoints: Provider patch baseline or size is unavailable."
            ),
            "{missing:?}"
        );
        let missing_non_empty = diff_checkpoints_input(
            &dir,
            provider_options(
                "refs/synara/checkpoints/raw/missing",
                Some("not a patch"),
                false,
                None,
            ),
        )
        .unwrap_err();
        assert_eq!(missing_non_empty.0, missing.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_patch_rejects_oversize_patch() {
        let dir = temp_repo();
        let baseline = "refs/synara/checkpoints/raw/turn-start/exact";
        run_git(&dir, &["update-ref", baseline, "HEAD"]);
        let oversize = "x".repeat(DIFF_MAX_OUTPUT_BYTES + 1);
        let error = diff_checkpoints_input(
            &dir,
            provider_options(baseline, Some(&oversize), false, None),
        )
        .unwrap_err();
        assert!(
            error.0.contains(
                "Checkpoint invariant violation in CheckpointStore.diffCheckpoints: Provider patch baseline or size is unavailable."
            ),
            "{error:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_patch_rejects_invalid_and_wrong_baseline_patches() {
        let dir = temp_repo();
        let baseline = "refs/synara/checkpoints/raw/turn-start/exact";
        run_git(&dir, &["update-ref", baseline, "HEAD"]);
        std::fs::write(dir.join("a.txt"), "after\n").unwrap();
        run_git(&dir, &["add", "a.txt"]);
        let provider_patch =
            git_capture(&dir, &["diff", "--cached", "--binary", "--full-index", baseline]);

        let invalid = diff_checkpoints_input(
            &dir,
            provider_options(baseline, Some("not a patch"), false, None),
        )
        .unwrap_err();
        assert!(
            invalid.0.contains(
                "Git command failed in CheckpointStore.diffCheckpoints: git apply --cached --whitespace=nowarn --"
            ),
            "{invalid:?}"
        );
        assert!(invalid.0.contains("failed"), "{invalid:?}");

        let mismatched_context = provider_patch.replace("-one", "-wrong baseline");
        assert_ne!(mismatched_context, provider_patch);
        let mismatch = diff_checkpoints_input(
            &dir,
            provider_options(baseline, Some(&mismatched_context), false, None),
        )
        .unwrap_err();
        assert!(
            mismatch.0.contains(
                "Git command failed in CheckpointStore.diffCheckpoints: git apply --cached --whitespace=nowarn --"
            ),
            "{mismatch:?}"
        );

        // A different baseline tree also rejects a patch reconstructed for another baseline.
        std::fs::write(dir.join("a.txt"), "different base\n").unwrap();
        run_git(&dir, &["add", "a.txt"]);
        run_git(&dir, &["commit", "-q", "-m", "Other baseline"]);
        let other_ref = "refs/synara/checkpoints/raw/turn-start/other";
        run_git(&dir, &["update-ref", other_ref, "HEAD"]);
        let wrong_baseline = diff_checkpoints_input(
            &dir,
            provider_options(other_ref, Some(&provider_patch), false, None),
        )
        .unwrap_err();
        assert!(
            wrong_baseline.0.contains(
                "Git command failed in CheckpointStore.diffCheckpoints: git apply --cached --whitespace=nowarn --"
            ),
            "{wrong_baseline:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_patch_honors_max_output_bytes() {
        let dir = temp_repo();
        let baseline = "refs/synara/checkpoints/raw/turn-start/exact";
        run_git(&dir, &["update-ref", baseline, "HEAD"]);
        std::fs::write(dir.join("a.txt"), "after\n").unwrap();
        run_git(&dir, &["add", "a.txt"]);
        let provider_patch =
            git_capture(&dir, &["diff", "--cached", "--binary", "--full-index", baseline]);

        let full = diff_checkpoints_input(
            &dir,
            provider_options(baseline, Some(&provider_patch), false, None),
        )
        .unwrap();
        assert!(full.contains("+after"), "{full}");

        let bounded = diff_checkpoints_input(
            &dir,
            provider_options(baseline, Some(&provider_patch), false, Some(8)),
        )
        .unwrap_err();
        assert!(
            bounded.0.contains(
                "Git command failed in CheckpointStore.diffCheckpoints: git diff --cached --patch"
            ),
            "{bounded:?}"
        );
        assert!(
            bounded.0.contains("output exceeded 8 bytes and was truncated."),
            "{bounded:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn placeholder_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_turns (
                thread_id TEXT NOT NULL,
                turn_id TEXT,
                state TEXT NOT NULL,
                requested_at TEXT NOT NULL,
                started_at TEXT,
                completed_at TEXT,
                checkpoint_turn_count INTEGER,
                checkpoint_ref TEXT,
                checkpoint_status TEXT,
                checkpoint_files_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE checkpoint_diff_blobs (
                thread_id TEXT NOT NULL,
                from_turn_count INTEGER NOT NULL,
                to_turn_count INTEGER NOT NULL,
                diff TEXT NOT NULL,
                created_at TEXT NOT NULL,
                UNIQUE (thread_id, from_turn_count, to_turn_count)
            );",
        )
        .unwrap();
        conn
    }

    #[test]
    fn parses_unified_diff_files_like_upstream() {
        let diff = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "index 1111111..2222222 100644\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,2 +1,3 @@\n",
            " one\n",
            "-two\n",
            "+two updated\n",
            "+three\n",
            "diff --git a/src/b.ts b/src/b.ts\n",
            "--- a/src/b.ts\n",
            "+++ b/src/b.ts\n",
            "@@ -3,2 +3,0 @@\n",
            "-old\n",
            "-stale\n",
        );
        assert_eq!(
            parse_unified_diff_files(diff),
            vec![
                json!({"path": "a.txt", "kind": "modified", "additions": 2, "deletions": 1}),
                json!({"path": "src/b.ts", "kind": "modified", "additions": 0, "deletions": 2}),
            ]
        );

        let rename = concat!(
            "diff --git a/src/old.ts b/src/new.ts\n",
            "similarity index 100%\n",
            "rename from src/old.ts\n",
            "rename to src/new.ts\n",
        );
        assert_eq!(
            parse_unified_diff_files(rename),
            vec![json!({
                "path": "src/new.ts",
                "kind": "renamed",
                "additions": 0,
                "deletions": 0,
            })]
        );

        let provider = concat!(
            "--- a/file.txt\n",
            "+++ a/file.txt\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "--- previous.txt\n",
            "+++ renamed.txt\n",
            "@@ -1 +1,2 @@\n",
            " retained\n",
            "+added\n",
        );
        assert_eq!(
            parse_unified_diff_files(provider),
            vec![
                json!({"path": "a/file.txt", "kind": "modified", "additions": 1, "deletions": 1}),
                json!({"path": "renamed.txt", "kind": "renamed", "additions": 1, "deletions": 0}),
            ]
        );

        let duplicate = concat!(
            "diff --git a/CLAUDE.md b/CLAUDE.md\n",
            "--- a/CLAUDE.md\n",
            "+++ b/CLAUDE.md\n",
            "@@ -1 +1,2 @@\n",
            "-one\n",
            "+one updated\n",
            "+two\n",
            "diff --git a/CLAUDE.md b/CLAUDE.md\n",
            "--- a/CLAUDE.md\n",
            "+++ b/CLAUDE.md\n",
            "@@ -4,2 +5,0 @@\n",
            "-three\n",
            "-four\n",
        );
        assert_eq!(
            parse_unified_diff_files(duplicate),
            vec![json!({
                "path": "CLAUDE.md",
                "kind": "modified",
                "additions": 2,
                "deletions": 3,
            })]
        );

        let added_deleted = concat!(
            "diff --git a/new.txt b/new.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/new.txt\n",
            "@@ -0,0 +1 @@\n",
            "+hello\n",
            "diff --git a/gone.txt b/gone.txt\n",
            "deleted file mode 100644\n",
            "--- a/gone.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-bye\n",
        );
        assert_eq!(
            parse_unified_diff_files(added_deleted),
            vec![
                json!({"path": "gone.txt", "kind": "deleted", "additions": 0, "deletions": 1}),
                json!({"path": "new.txt", "kind": "added", "additions": 1, "deletions": 0}),
            ]
        );
    }

    #[test]
    fn turn_start_baseline_captures_exact_pre_turn_tree_once() {
        let dir = temp_repo();
        std::fs::write(dir.join("a.txt"), "pre-turn dirty\n").unwrap();
        std::fs::write(dir.join("new.txt"), "pre-turn new\n").unwrap();
        let thread_id = "thread-1";
        let turn_id = "turn-1";
        let reference = ref_for_turn_start(thread_id, turn_id);
        let first = capture_turn_start_baseline(thread_id, turn_id, &dir)
            .unwrap()
            .expect("turn-start baseline");
        assert_eq!(ref_commit(&dir, &reference).as_deref(), Some(first.as_str()));
        assert_eq!(
            git_stdout(&dir, OP_TEST, &["show", &format!("{reference}:a.txt")]).unwrap(),
            "pre-turn dirty"
        );
        assert_eq!(
            git_stdout(&dir, OP_TEST, &["show", &format!("{reference}:new.txt")]).unwrap(),
            "pre-turn new"
        );

        std::fs::write(dir.join("a.txt"), "provider edit\n").unwrap();
        std::fs::remove_file(dir.join("new.txt")).unwrap();
        let repeated = capture_turn_start_baseline(thread_id, turn_id, &dir)
            .unwrap()
            .expect("existing baseline");
        assert_eq!(repeated, first);
        assert_eq!(
            git_stdout(&dir, OP_TEST, &["show", &format!("{reference}:a.txt")]).unwrap(),
            "pre-turn dirty"
        );
        assert_eq!(
            git_stdout(&dir, OP_TEST, &["show", &format!("{reference}:new.txt")]).unwrap(),
            "pre-turn new"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turn_live_snapshot_refs_are_immutable_per_revision() {
        let dir = temp_repo();
        let thread_id = "thread-live";
        let turn_id = "turn-live";
        std::fs::write(dir.join("a.txt"), "live one\n").unwrap();
        let first = capture_turn_live_snapshot(thread_id, turn_id, "event-1", &dir)
            .unwrap()
            .expect("first live snapshot");
        let first_ref = ref_for_turn_live(thread_id, turn_id, "event-1");
        assert_eq!(git_stdout(&dir, OP_TEST, &["rev-parse", &first_ref]).unwrap(), first);

        std::fs::write(dir.join("a.txt"), "live two\n").unwrap();
        let repeated = capture_turn_live_snapshot(thread_id, turn_id, "event-1", &dir)
            .unwrap()
            .expect("existing live snapshot");
        assert_eq!(repeated, first);
        assert_eq!(
            git_stdout(&dir, OP_TEST, &["show", &format!("{first_ref}:a.txt")]).unwrap(),
            "live one"
        );

        let second = capture_turn_live_snapshot(thread_id, turn_id, "event-2", &dir)
            .unwrap()
            .expect("second live snapshot");
        let second_ref = ref_for_turn_live(thread_id, turn_id, "event-2");
        assert_ne!(first_ref, second_ref);
        assert_ne!(first, second);
        assert_eq!(
            git_stdout(&dir, OP_TEST, &["show", &format!("{second_ref}:a.txt")]).unwrap(),
            "live two"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_diff_placeholder_updates_live_turn_and_preserves_real_checkpoint() {
        let conn = placeholder_conn();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_files_json) \
             VALUES ('thread-1', 'turn-1', 'running', '2026-01-01T00:00:00.000Z', '[]')",
            [],
        )
        .unwrap();
        let one_file = concat!(
            "diff --git a/file.txt b/file.txt\n",
            "--- a/file.txt\n",
            "+++ b/file.txt\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
        );
        assert!(project_provider_diff_placeholder(
            &conn,
            "thread-1",
            "turn-1",
            "evt-first",
            one_file
        )
        .unwrap());
        let (count, reference, status, files): (i64, String, String, String) = conn
            .query_row(
                "SELECT checkpoint_turn_count, checkpoint_ref, checkpoint_status, \
                 checkpoint_files_json FROM projection_turns \
                 WHERE thread_id = 'thread-1' AND turn_id = 'turn-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(reference, "provider-diff:evt-first");
        assert_eq!(status, "missing");
        let parsed_files: Value = serde_json::from_str(&files).unwrap();
        assert_eq!(
            parsed_files,
            json!([{"path": "file.txt", "kind": "modified", "additions": 1, "deletions": 1}])
        );

        let two_files = concat!(
            "diff --git a/file.txt b/file.txt\n",
            "--- a/file.txt\n",
            "+++ b/file.txt\n",
            "@@ -1 +1,2 @@\n",
            "-old\n",
            "+new\n",
            "+again\n",
            "diff --git a/src/next.ts b/src/next.ts\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/src/next.ts\n",
            "@@ -0,0 +1 @@\n",
            "+export {};\n",
        );
        assert!(project_provider_diff_placeholder(
            &conn,
            "thread-1",
            "turn-1",
            "evt-second",
            two_files
        )
        .unwrap());
        let (count, reference, status, files): (i64, String, String, String) = conn
            .query_row(
                "SELECT checkpoint_turn_count, checkpoint_ref, checkpoint_status, \
                 checkpoint_files_json FROM projection_turns \
                 WHERE thread_id = 'thread-1' AND turn_id = 'turn-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(reference, "provider-diff:evt-second");
        assert_eq!(status, "missing");
        let parsed_files: Value = serde_json::from_str(&files).unwrap();
        assert_eq!(
            parsed_files,
            json!([
                {"path": "file.txt", "kind": "modified", "additions": 2, "deletions": 1},
                {"path": "src/next.ts", "kind": "added", "additions": 1, "deletions": 0},
            ])
        );

        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_turn_count, \
              checkpoint_ref, checkpoint_status, checkpoint_files_json) \
             VALUES ('thread-2', 'turn-prev', 'completed', '2026-01-01T00:00:00.000Z', \
                     1, 'refs/synara/checkpoints/t/turn/1', 'ready', '[]'), \
                    ('thread-2', 'turn-2', 'running', '2026-01-01T00:00:01.000Z', \
                     NULL, NULL, NULL, '[]')",
            [],
        )
        .unwrap();
        assert!(project_provider_diff_placeholder(
            &conn,
            "thread-2",
            "turn-2",
            "evt-next",
            one_file
        )
        .unwrap());
        let next_count: i64 = conn
            .query_row(
                "SELECT checkpoint_turn_count FROM projection_turns \
                 WHERE thread_id = 'thread-2' AND turn_id = 'turn-2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(next_count, 2);

        assert!(!project_provider_diff_placeholder(
            &conn,
            "thread-2",
            "turn-prev",
            "evt-late",
            one_file
        )
        .unwrap());
        let preserved_ref: String = conn
            .query_row(
                "SELECT checkpoint_ref FROM projection_turns \
                 WHERE thread_id = 'thread-2' AND turn_id = 'turn-prev'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preserved_ref, "refs/synara/checkpoints/t/turn/1");
    }

    #[test]
    fn turn_completion_capture_reuses_provider_diff_placeholder_slot() {
        let dir = temp_repo();
        let thread_id = "thread-cap";
        let turn_id = "turn-cap";
        let baseline_ref = ref_for_turn_start(thread_id, turn_id);
        capture_turn_start_baseline(thread_id, turn_id, &dir)
            .unwrap()
            .expect("turn-start baseline");
        let conn = placeholder_conn();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, checkpoint_turn_count, \
              checkpoint_ref, checkpoint_status, checkpoint_files_json) \
             VALUES (?1, ?2, 'running', '2026-01-01T00:00:00.000Z', \
                     1, 'provider-diff:evt-live', 'missing', '[]')",
            params![thread_id, turn_id],
        )
        .unwrap();
        std::fs::write(dir.join("a.txt"), "after\n").unwrap();
        capture_turn_checkpoint_with_conn(&conn, thread_id, turn_id, &dir).unwrap();
        let (count, reference, status): (i64, String, String) = conn
            .query_row(
                "SELECT checkpoint_turn_count, checkpoint_ref, checkpoint_status \
                 FROM projection_turns WHERE thread_id = ?1 AND turn_id = ?2",
                params![thread_id, turn_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(reference, ref_for_turn(thread_id, 1));
        assert_eq!(status, "ready");
        assert!(ref_commit(&dir, &reference).is_some());
        assert!(ref_commit(&dir, &baseline_ref).is_some());
        let blob: String = conn
            .query_row(
                "SELECT diff FROM checkpoint_diff_blobs \
                 WHERE thread_id = ?1 AND from_turn_count = 0 AND to_turn_count = 1",
                params![thread_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(blob.contains("+after"), "{blob}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
