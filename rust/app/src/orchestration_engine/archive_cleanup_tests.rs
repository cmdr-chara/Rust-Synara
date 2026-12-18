use super::*;
use std::path::{Path, PathBuf};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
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

fn init_repo(home: &Path) -> PathBuf {
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Archive Cleanup Test"]);
    git(
        &repo,
        &["config", "user.email", "archive-cleanup@example.test"],
    );
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "seed"]);
    repo
}

fn add_worktree(home: &Path, repo: &Path, branch: &str) -> PathBuf {
    let worktree = home.join("worktrees").join(branch).join("synara");
    std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
    git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            worktree.to_str().unwrap(),
            "HEAD",
        ],
    );
    worktree
}

fn insert_project(conn: &Connection, project_id: &str, workspace_root: &Path) {
    let now = crate::todo::iso_now_ms();
    conn.execute(
        "INSERT INTO projection_projects \
         (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
         VALUES (?1, 'project', ?2, ?3, '[]', ?4, ?4)",
        params![
            project_id,
            format!("Project {project_id}"),
            workspace_root.to_string_lossy().to_string(),
            now
        ],
    )
    .unwrap();
}

fn insert_thread(
    conn: &Connection,
    thread_id: &str,
    project_id: &str,
    worktree_path: Option<&Path>,
    associated_worktree_path: Option<&Path>,
    session_status: Option<&str>,
) {
    let now = crate::todo::iso_now_ms();
    conn.execute(
        "INSERT INTO projection_threads \
         (thread_id, project_id, title, created_at, updated_at, runtime_mode, interaction_mode, \
          model_selection_json, env_mode, worktree_path, associated_worktree_path) \
         VALUES (?1, ?2, ?3, ?4, ?4, 'full-access', 'default', ?5, 'worktree', ?6, ?7)",
        params![
            thread_id,
            project_id,
            format!("Thread {thread_id}"),
            now,
            json!({"provider": "codex", "model": "fixture-model"}).to_string(),
            worktree_path.map(|path| path.to_string_lossy().to_string()),
            associated_worktree_path.map(|path| path.to_string_lossy().to_string()),
        ],
    )
    .unwrap();
    if let Some(status) = session_status {
        conn.execute(
            "INSERT OR REPLACE INTO projection_thread_sessions \
             (thread_id, status, provider_name, active_turn_id, updated_at, runtime_mode) \
             VALUES (?1, ?2, 'fixture', NULL, ?3, 'full-access')",
            params![thread_id, status, now],
        )
        .unwrap();
    }
}

fn command(kind: &str, thread_id: &str, command_id: &str) -> Map<String, Value> {
    let mut command = Map::new();
    command.insert("type".into(), json!(kind));
    command.insert("commandId".into(), json!(command_id));
    command.insert("threadId".into(), json!(thread_id));
    command.insert("createdAt".into(), json!(iso_now_ms()));
    command
}

fn request_archive_cleanup(
    repo: &Path,
    worktree: &Path,
    thread_id: &str,
    sequence: i64,
    force: bool,
) -> Result<Option<Value>, WsErr> {
    crate::git_domain::handle(
        "git.removeWorktree",
        &json!({
            "cwd": repo.to_string_lossy().to_string(),
            "path": worktree.to_string_lossy().to_string(),
            "force": force,
            "reclaimTemporaryBranch": false,
            "archiveCleanup": {
                "threadId": thread_id,
                "archiveSequence": sequence,
            },
        }),
    )
}

#[test]
fn archive_command_leaves_worktree_cleanup_to_the_client() {
    let state = TestState::new("removes");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "topic");
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(
        &conn,
        "t1",
        "p",
        Some(&worktree),
        Some(&worktree),
        Some("stopped"),
    );
    drop(conn);

    let value = thread_archive(&command("thread.archive", "t1", "cmd-archive"), true).unwrap();
    assert!(value.get("sequence").and_then(Value::as_i64).is_some());
    assert!(
        worktree.exists(),
        "the server must not release worktrees without a client request"
    );
}

#[test]
fn validated_archive_cleanup_releases_a_clean_managed_worktree_and_keeps_its_branch() {
    let state = TestState::new("removes-validated");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "topic");
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(
        &conn,
        "t1",
        "p",
        Some(&worktree),
        Some(&worktree),
        Some("stopped"),
    );
    drop(conn);

    let value = thread_archive(&command("thread.archive", "t1", "cmd-archive"), true).unwrap();
    let sequence = value.get("sequence").and_then(Value::as_i64).unwrap();
    request_archive_cleanup(&repo, &worktree, "t1", sequence, false).unwrap();

    assert!(!worktree.exists(), "managed worktree must be removed");
    assert!(
        !worktree.parent().unwrap().exists(),
        "empty managed parent is removed"
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--verify", "refs/heads/topic"])
            .output()
            .unwrap()
            .status
            .success(),
        "automatic archive cleanup preserves the branch"
    );
}

#[test]
fn archive_cleanup_falls_back_to_the_associated_worktree_after_moving_local() {
    let state = TestState::new("associated");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "topic-associated");
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(&conn, "t1", "p", None, Some(&worktree), Some("stopped"));
    drop(conn);

    let value = thread_archive(&command("thread.archive", "t1", "cmd-associated"), true).unwrap();
    let sequence = value.get("sequence").and_then(Value::as_i64).unwrap();
    request_archive_cleanup(&repo, &worktree, "t1", sequence, false).unwrap();
    assert!(!worktree.exists());
}

#[test]
fn cleanup_is_refused_after_the_thread_was_restored() {
    let state = TestState::new("restored");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "topic-restored");
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(
        &conn,
        "t1",
        "p",
        Some(&worktree),
        Some(&worktree),
        Some("stopped"),
    );
    drop(conn);

    let value = thread_archive(&command("thread.archive", "t1", "cmd-restore"), true).unwrap();
    let sequence = value.get("sequence").and_then(Value::as_i64).unwrap();
    thread_archive(
        &command("thread.unarchive", "t1", "cmd-restore-undo"),
        false,
    )
    .unwrap();

    let error = request_archive_cleanup(&repo, &worktree, "t1", sequence, false).unwrap_err();
    assert_eq!(error.0, "Archive cleanup is no longer safe for this task.");
    assert!(worktree.exists());
}

#[test]
fn thread_delete_keeps_shared_checkouts_and_rejects_restored_chats() {
    let state = TestState::new("shared-delete");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "shared");
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(&conn, "t1", "p", None, Some(&worktree), Some("stopped"));
    insert_thread(&conn, "t2", "p", Some(&worktree), None, Some("stopped"));
    let mut request = command("thread.delete", "t1", "delete");
    request.insert("archivedWorktree".into(), json!(worktree));
    assert!(thread_delete(&request).is_err());
    request.remove("archivedWorktree");
    thread_delete(&request).unwrap();
    assert!(worktree.exists());
}

#[test]
fn cleanup_is_refused_while_another_thread_owns_the_worktree() {
    let state = TestState::new("owners");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "topic-owned");
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(
        &conn,
        "t1",
        "p",
        Some(&worktree),
        Some(&worktree),
        Some("stopped"),
    );
    drop(conn);

    let value = thread_archive(&command("thread.archive", "t1", "cmd-owner"), true).unwrap();
    let sequence = value.get("sequence").and_then(Value::as_i64).unwrap();

    let conn = state.conn();
    insert_thread(&conn, "t2", "p", Some(&worktree), None, Some("stopped"));
    drop(conn);

    let error = request_archive_cleanup(&repo, &worktree, "t1", sequence, false).unwrap_err();
    assert_eq!(error.0, "Another task still refers to this worktree.");
    assert!(worktree.exists());
}

#[test]
fn dirty_worktree_survives_archive_cleanup_without_a_retry() {
    let state = TestState::new("dirty");
    let repo = init_repo(&state.home);
    let worktree = add_worktree(&state.home, &repo, "topic-dirty");
    std::fs::write(worktree.join("a.txt"), "uncommitted\n").unwrap();
    let conn = state.conn();
    insert_project(&conn, "p", &repo);
    insert_thread(
        &conn,
        "t1",
        "p",
        Some(&worktree),
        Some(&worktree),
        Some("stopped"),
    );
    drop(conn);

    let value = thread_archive(&command("thread.archive", "t1", "cmd-dirty"), true).unwrap();
    let sequence = value.get("sequence").and_then(Value::as_i64).unwrap();
    let error = request_archive_cleanup(&repo, &worktree, "t1", sequence, true).unwrap_err();
    assert!(
        error.0.contains("contains modified or untracked files"),
        "{}",
        error.0
    );
    assert!(worktree.exists(), "dirty checkout is never force-removed");
    assert_eq!(
        std::fs::read_to_string(worktree.join("a.txt")).unwrap(),
        "uncommitted\n"
    );
}
