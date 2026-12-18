use super::{
    Connection, Map, OptionalExtension, PathBuf, Value, WsErr, err, handle, iso_ms, iso_now_ms,
    json, open_state_rw, root_within, uuid_v4,
};

/// Thread retention sweep, port of upstream threadRetention.ts: threads
/// inactive for seven days archive themselves so the inbox stays the working
/// set. The guards match upstream exactly: never archived/deleted threads,
/// never a busy one (running session or turn, unanswered approvals or input),
/// never a thread an enabled automation still continues. Inactivity reads the
/// newest of the user-message, update and creation timestamps because forked
/// threads can inherit old message times.
pub fn archive_inactive_threads() -> usize {
    const RETENTION_UNUSED_MS: i64 = 7 * 24 * 60 * 60 * 1000;
    let Ok(conn) = open_state_rw() else { return 0 };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    // Threads an enabled automation continues stay protected.
    let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT target_thread_id FROM automation_definitions WHERE enabled = 1 AND target_thread_id IS NOT NULL",
    ) {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            for row in rows.filter_map(|r| r.ok()) {
                protected.insert(row);
            }
        }
    }
    let rows: Vec<(
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        i64,
    )> = conn
        .prepare(
            "SELECT thread_id, latest_user_message_at, updated_at, created_at, \
                    pending_approval_count, pending_user_input_count \
             FROM projection_threads \
             WHERE archived_at IS NULL AND deleted_at IS NULL",
        )
        .and_then(|mut st| {
            Ok(st
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let mut candidates: Vec<String> = Vec::new();
    for (thread_id, user_at, updated_at, created_at, approvals, inputs) in rows {
        if protected.contains(&thread_id) {
            continue;
        }
        if approvals > 0 || inputs > 0 {
            continue;
        }
        // Busy: running session or in-flight turn.
        let busy: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_thread_sessions \
                 WHERE thread_id = ?1 AND (status IN ('starting','running') OR active_turn_id IS NOT NULL)",
                [&thread_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|c| c > 0)
            .unwrap_or(true);
        if busy {
            continue;
        }
        let turn_busy: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_turns WHERE thread_id = ?1 AND state = 'running'",
                [&thread_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|c| c > 0)
            .unwrap_or(true);
        if turn_busy {
            continue;
        }
        let mut last_activity: i64 = 0;
        for value in [user_at, updated_at, created_at].into_iter().flatten() {
            if let Some(ms) = iso_ms(&value) {
                last_activity = last_activity.max(ms);
            }
        }
        if last_activity == 0 || now_ms - last_activity < RETENTION_UNUSED_MS {
            continue;
        }
        candidates.push(thread_id);
    }
    drop(conn);
    let mut archived = 0usize;
    for thread_id in candidates.into_iter().take(25) {
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.archive"));
        cmd.insert(
            "commandId".into(),
            json!(format!("thread-retention:{}", uuid_v4())),
        );
        cmd.insert("threadId".into(), json!(thread_id));
        cmd.insert("createdAt".into(), json!(iso_now_ms()));
        if handle("orchestration.dispatchCommand", &Value::Object(cmd)).is_ok() {
            archived += 1;
        }
    }
    archived
}

struct ThreadCheckpointCleanup {
    cwd: Option<PathBuf>,
    checkpoint_refs: Vec<String>,
}

fn resolve_project_cwd_for_checkpoint_cleanup(
    project_kind: Option<&str>,
    workspace_root: Option<&str>,
    worktree_path: Option<&str>,
) -> Option<String> {
    if project_kind == Some("chat") && worktree_path.unwrap_or("").is_empty() {
        return None;
    }
    workspace_root.map(str::to_string)
}

fn resolve_thread_workspace_cwd_for_cleanup(
    project_kind: Option<&str>,
    workspace_root: Option<&str>,
    env_mode: Option<&str>,
    worktree_path: Option<&str>,
    working_directory: Option<&str>,
) -> Option<String> {
    let project_cwd =
        resolve_project_cwd_for_checkpoint_cleanup(project_kind, workspace_root, worktree_path);
    let worktree = worktree_path.filter(|value| !value.is_empty());
    let working = working_directory.filter(|value| !value.is_empty());
    let mode = if worktree.is_some() {
        "worktree"
    } else {
        match env_mode {
            Some("local") | Some("worktree") => env_mode.unwrap_or("local"),
            _ => "local",
        }
    };
    if mode == "worktree" {
        if let (Some(worktree), Some(working)) = (worktree, working) {
            let has_parent = working
                .replace('\\', "/")
                .split('/')
                .any(|part| part == "..");
            if !has_parent && root_within(working, worktree) {
                return Some(working.to_string());
            }
        }
        return worktree_path.map(str::to_string);
    }
    working_directory.map(str::to_string).or(project_cwd)
}

fn load_thread_checkpoint_cleanup(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<ThreadCheckpointCleanup>, WsErr> {
    let thread: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT t.env_mode, t.worktree_path, t.working_directory, p.kind, p.workspace_root \
             FROM projection_threads t \
             LEFT JOIN projection_projects p ON p.project_id = t.project_id \
             WHERE t.thread_id = ?1",
            [thread_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|e| err(format!("checkpoint cleanup thread lookup: {e}")))?;
    let Some((env_mode, worktree_path, working_directory, project_kind, workspace_root)) = thread
    else {
        return Ok(None);
    };

    let turn_rows: Vec<(Option<String>, Option<String>)> = {
        let mut stmt = conn
            .prepare(
                "SELECT turn_id, checkpoint_ref FROM projection_turns \
                 WHERE thread_id = ?1 AND (turn_id IS NOT NULL OR checkpoint_ref IS NOT NULL) \
                 ORDER BY row_id ASC",
            )
            .map_err(|e| err(format!("checkpoint cleanup turns: {e}")))?;
        let rows = stmt
            .query_map([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|e| err(format!("checkpoint cleanup turns: {e}")))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| err(format!("checkpoint cleanup turns: {e}")))?
    };
    let message_rows: Vec<Option<String>> = {
        let mut stmt = conn
            .prepare(
                "SELECT message_id FROM projection_thread_messages \
                 WHERE thread_id = ?1 AND message_id IS NOT NULL ORDER BY message_id ASC",
            )
            .map_err(|e| err(format!("checkpoint cleanup messages: {e}")))?;
        let rows = stmt
            .query_map([thread_id], |row| row.get::<_, Option<String>>(0))
            .map_err(|e| err(format!("checkpoint cleanup messages: {e}")))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| err(format!("checkpoint cleanup messages: {e}")))?
    };

    let cwd = resolve_thread_workspace_cwd_for_cleanup(
        project_kind.as_deref(),
        workspace_root.as_deref(),
        env_mode.as_deref(),
        worktree_path.as_deref(),
        working_directory.as_deref(),
    );
    let has_persisted_checkpoint_ref = turn_rows.iter().any(|(_, reference)| {
        reference.as_deref().is_some_and(|raw| {
            !raw.trim().is_empty()
                && crate::checkpointing::is_managed_checkpoint_ref_for_thread(raw, thread_id)
        })
    });
    let checkpoint_refs = if cwd.is_some() || has_persisted_checkpoint_ref {
        crate::checkpointing::checkpoint_refs_for_thread_purge(thread_id, &turn_rows, &message_rows)
    } else {
        Vec::new()
    };
    Ok(Some(ThreadCheckpointCleanup {
        cwd: cwd.map(PathBuf::from),
        checkpoint_refs,
    }))
}

/// Hard-delete counterpart of upstream's deletion purge: soft-deleted threads
/// past a one-hour grace are physically removed with their dependent rows,
/// after their profile-stat aggregates are snapshotted into the
/// `profile_stats_deleted_*` tables so profile statistics survive the purge.
/// Only manual deletes (a latest `thread.deleted` event not issued by retention)
/// are purged; legacy retention deletes and unknown provenance are kept.
pub fn purge_deleted_threads() -> usize {
    let Ok(conn) = open_state_rw() else { return 0 };
    let grace_ms: i64 = 60 * 60 * 1000;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT t.thread_id, t.deleted_at FROM projection_threads t \
             WHERE t.deleted_at IS NOT NULL \
               AND ( \
                 SELECT td.command_id FROM orchestration_events td \
                 WHERE td.event_type = 'thread.deleted' AND td.stream_id = t.thread_id \
                 ORDER BY td.sequence DESC LIMIT 1 \
               ) NOT LIKE 'thread-retention:%'",
        )
        .and_then(|mut st| {
            Ok(st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>())
        })
        .unwrap_or_default();
    let mut purged = 0usize;
    for (thread_id, deleted_at) in rows {
        let Some(ms) = iso_ms(&deleted_at) else {
            continue;
        };
        if now_ms - ms < grace_ms {
            continue;
        }
        // Never purge while anything is still in flight for the thread.
        let busy: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_turns WHERE thread_id = ?1 AND state = 'running'",
                [&thread_id],
                |r| r.get::<_, i64>(0),
            )
            .map(|c| c > 0)
            .unwrap_or(true);
        if busy {
            continue;
        }
        // Checkpoint ownership is loaded before the transaction; ref deletion
        // happens only after the DB purge commits.
        let cleanup = match load_thread_checkpoint_cleanup(&conn, &thread_id) {
            Ok(Some(cleanup)) => cleanup,
            Ok(None) => continue,
            Err(_) => continue,
        };
        let Ok(tx) = conn.unchecked_transaction() else {
            continue;
        };
        // Snapshot and hard delete in one transaction so a failed, fenced or
        // interrupted purge can be replayed without losing or duplicating data.
        match crate::stats::purge_thread_with_stats_snapshot(&tx, &thread_id) {
            Ok(true) => {}
            _ => {
                let _ = tx.rollback();
                continue;
            }
        }
        if tx.commit().is_err() {
            continue;
        }
        if !cleanup.checkpoint_refs.is_empty() {
            match cleanup.cwd {
                None => eprintln!(
                    "profile stats archive skipped checkpoint ref cleanup because workspace is unavailable for thread {thread_id} ({} ref(s))",
                    cleanup.checkpoint_refs.len()
                ),
                Some(cwd) => {
                    if !crate::checkpointing::is_git_repo(&cwd) {
                        eprintln!(
                            "profile stats archive skipped checkpoint ref cleanup because workspace is not a git repository for thread {thread_id}: {}",
                            cwd.display()
                        );
                    } else if let Err(error) =
                        crate::checkpointing::delete_checkpoint_refs_for_thread_purge(
                            &cwd,
                            &thread_id,
                            &cleanup.checkpoint_refs,
                        )
                    {
                        eprintln!(
                            "profile stats archive could not delete checkpoint refs after purge for thread {thread_id}: {}",
                            error.0
                        );
                    }
                }
            }
        }
        purged += 1;
    }
    purged
}

/// Snooze expiry counterpart of upstream's ThreadSnoozeReactor: rows whose
/// `snoozed_until` passed are woken by clearing the deadline through the same
/// guarded `thread.meta.update` (expectedSnoozedUntil), so a newer schedule or
/// cancellation always wins the race instead of being clobbered.
pub fn fire_due_thread_snoozes() -> usize {
    let Ok(conn) = open_state_rw() else { return 0 };
    let rows: Vec<(String, String)> = conn
        .prepare(
            "SELECT thread_id, snoozed_until FROM projection_threads \
             WHERE snoozed_until IS NOT NULL AND deleted_at IS NULL AND archived_at IS NULL",
        )
        .and_then(|mut st| {
            Ok(st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|row| row.ok())
                .collect::<Vec<_>>())
        })
        .unwrap_or_default();
    drop(conn);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut fired = 0usize;
    for (thread_id, deadline) in rows {
        let Some(deadline_ms) = iso_ms(&deadline) else {
            continue;
        };
        if deadline_ms > now_ms {
            continue;
        }
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.meta.update"));
        cmd.insert(
            "commandId".into(),
            json!(format!("snooze-expire:{}:{}", thread_id, deadline)),
        );
        cmd.insert("threadId".into(), json!(thread_id));
        cmd.insert("snoozedUntil".into(), Value::Null);
        cmd.insert("expectedSnoozedUntil".into(), json!(deadline));
        cmd.insert("createdAt".into(), json!(iso_now_ms()));
        if handle("orchestration.dispatchCommand", &Value::Object(cmd)).is_ok() {
            fired += 1;
        }
    }
    fired
}
