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
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::orchestration_engine::open_state_rw;
use crate::todo::WsErr;

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

const REFS_PREFIX: &str = "refs/synara/checkpoints";
const DIFF_MAX_OUTPUT_BYTES: usize = 10_000_000;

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

fn thread_token(thread_id: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(thread_id.as_bytes())
}

fn ref_for_turn(thread_id: &str, turn_count: i64) -> String {
    format!(
        "{REFS_PREFIX}/{}/turn/{turn_count}",
        thread_token(thread_id)
    )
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

/// Capture the full worktree state (tracked + untracked, honoring ignore rules)
/// into `reference`. No-op when the ref already exists. Returns the commit id.
fn capture(cwd: &Path, reference: &str) -> Result<Option<String>, WsErr> {
    if let Some(existing) = ref_commit(cwd, reference) {
        return Ok(Some(existing));
    }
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

        let mut commit_args: Vec<String> = vec![tree_id.clone()];
        if let Some(head) = head_commit(cwd) {
            commit_args.push("-p".into());
            commit_args.push(head);
        }
        let message = format!(
            "synara checkpoint\n\nSynara-Head: {}",
            head_commit(cwd).unwrap_or_default()
        );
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

/// `git diff` between two refs, bounded like upstream
/// (`CHECKPOINT_DIFF_MAX_OUTPUT_BYTES`); empty-string diff when the refs
/// resolve to the same tree. None when either ref is missing.
///
/// The argument list mirrors upstream `diffCheckpoints` so stored patches keep
/// the same hunk minimization, prefixes, and external-diff/textconv isolation.
fn diff_refs(cwd: &Path, from_ref: &str, to_ref: &str) -> Option<String> {
    if ref_commit(cwd, from_ref).is_none() || ref_commit(cwd, to_ref).is_none() {
        return None;
    }
    let args = [
        "diff",
        "--patch",
        "--minimal",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-relative",
        from_ref,
        to_ref,
    ];
    let _admission = admit(cwd, OP_DIFF, &args).ok()?;
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let bytes = if out.stdout.len() > DIFF_MAX_OUTPUT_BYTES {
        out.stdout[..DIFF_MAX_OUTPUT_BYTES].to_vec()
    } else {
        out.stdout
    };
    Some(String::from_utf8_lossy(&bytes).to_string())
}

/// Names of files differing between two refs, newline-free `-z` parsing.
/// Upstream turnSummary files carry per-file stats; capture them at write
/// time via --numstat + --name-status so readers never re-parse the diff.
///
/// `--no-renames` matches upstream `changedPaths`: a rename is reported as a
/// delete plus an add so the path set is the same one upstream diffs and
/// filters, and partial-path consumers never see a synthetic rename entry.
fn changed_files(cwd: &Path, from_ref: &str, to_ref: &str) -> Vec<Value> {
    let stats = git(
        cwd,
        OP_CHANGED_PATHS,
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-relative",
            from_ref,
            to_ref,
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
            from_ref,
            to_ref,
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

/// Latest checkpoint turn count recorded for the thread, 0 when none.
fn latest_turn_count(conn: &Connection, thread_id: &str) -> i64 {
    conn.query_row(
        "SELECT COALESCE(MAX(checkpoint_turn_count), 0) FROM projection_turns \
         WHERE thread_id = ?1 AND checkpoint_turn_count IS NOT NULL",
        params![thread_id],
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

    // Turns with no recorded row (or an existing checkpoint) are not recaptured.
    let already: Option<String> = conn
        .query_row(
            "SELECT checkpoint_ref FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id = ?2",
            params![thread_id, turn_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten();
    if already.as_deref().is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }

    let prev_count = latest_turn_count(&conn, thread_id);
    let turn_count = prev_count + 1;
    let reference = ref_for_turn(thread_id, turn_count);
    let commit = capture(root, &reference)?;
    let Some(_commit) = commit else {
        return Ok(());
    };
    crate::projects_search::clear_workspace_index_cache(root);

    // The base state of the thread: the first turn's parent commit. Upstream
    // uses dedicated turn-start refs; the Rust port anchors the full-thread
    // diff at the first checkpoint's parent, which is the same worktree state
    // for threads that began inside Synara.
    let files_json;
    if prev_count == 0 {
        // First checkpoint of the thread: capture the parent state as turn/0
        // when HEAD exists, so the full-thread range has a real anchor.
        if head_commit(root).is_some() {
            let base_ref = ref_for_turn(thread_id, 0);
            // turn/0 mirrors the pre-turn tree: HEAD plus nothing else. When
            // the working tree already differed from HEAD before the first
            // turn, that drift is attributed to the first turn — the same
            // simplification noted in the projection comments.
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
    let message = format!("synara checkpoint base\n\nSynara-Head: {head}");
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
    let update = git(cwd, OP_CAPTURE, &["update-ref", reference, &commit_id], None)?;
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
pub(crate) fn spawn_revert(thread_id: String, turn_count: i64, root: PathBuf) {
    std::thread::spawn(move || {
        let outcome = revert_inner(&thread_id, turn_count, &root);
        crate::projects_search::clear_workspace_index_cache(&root);
        let now = crate::todo::iso_now_ms();
        let mut command = serde_json::Map::new();
        command.insert("type".into(), json!("thread.revert.complete"));
        command.insert(
            "commandId".into(),
            json!(format!("revert-complete:{thread_id}:{turn_count}")),
        );
        command.insert("threadId".into(), json!(thread_id));
        command.insert("createdAt".into(), json!(now));
        command.insert("turnCount".into(), json!(turn_count));
        match outcome {
            Ok(()) => {
                let _ = crate::orchestration_engine::handle(
                    "orchestration.dispatchCommand",
                    &serde_json::Value::Object(command),
                );
            }
            Err(e) => {
                let mut fail = serde_json::Map::new();
                fail.insert("type".into(), json!("thread.activity.append"));
                fail.insert(
                    "commandId".into(),
                    json!(format!("revert-failed:{thread_id}:{turn_count}")),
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
fn restore_checkpoint(cwd: &Path, reference: &str) -> Result<bool, WsErr> {
    let Some(commit) = ref_commit(cwd, reference) else {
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

fn revert_inner(thread_id: &str, turn_count: i64, root: &Path) -> Result<(), WsErr> {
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
    let _ = capture(root, &rescue);

    if !restore_checkpoint(root, &reference)? {
        return Err(err(format!("checkpoint ref {reference} not found")));
    }
    // The rescue ref stays in place — it is the user's only copy of the
    // pre-revert state. Upstream deletes it after the conversation rollback
    // commits; the Rust port keeps it since refs cost nothing and are hidden.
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
            !restore_checkpoint(&dir, "refs/synara/checkpoints/t/missing").unwrap(),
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

        assert!(restore_checkpoint(&dir, reference).unwrap());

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
}
