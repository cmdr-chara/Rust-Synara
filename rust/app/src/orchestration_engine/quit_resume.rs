use super::{
    Map, OptionalExtension, PathBuf, Value, WsErr, err, handle, iso_now_ms, json, latest_turn,
    open_state_rw, params, resume_precondition_violation, state_dir, thread_has_in_flight, uuid_v4,
};

const DEFAULT_PROMPT: &str =
    "Synara was closed while this chat was still running. Continue where you left off.";
const MAX_PROMPT_CHARS: usize = 2_000;

fn claim_path() -> PathBuf {
    PathBuf::from(state_dir()).join("quit-resume.json.claimed")
}

// Capture before reconciliation closes turns and settles pending decisions.
fn crash_record() -> Result<Option<Value>, WsErr> {
    let conn = open_state_rw()?;
    let mut stmt = conn.prepare(
        "SELECT t.thread_id, v.turn_id
         FROM projection_thread_sessions s
         JOIN projection_threads t ON s.thread_id=t.thread_id
         JOIN projection_projects p ON p.project_id=t.project_id
         JOIN projection_turns v ON v.rowid=(
             SELECT rowid FROM projection_turns
             WHERE thread_id=t.thread_id AND turn_id IS NOT NULL AND turn_id<>''
             ORDER BY requested_at DESC, turn_id DESC LIMIT 1)
         LEFT JOIN projection_thread_messages m ON m.rowid=(
             SELECT rowid FROM projection_thread_messages
             WHERE thread_id=t.thread_id AND turn_id=v.turn_id AND role='user'
             ORDER BY created_at DESC, rowid DESC LIMIT 1)
         WHERE s.status='running' AND v.state='running' AND v.started_at IS NOT NULL
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND t.parent_thread_id IS NULL
           AND p.deleted_at IS NULL AND COALESCE(p.kind,'')<>'group'
           AND COALESCE(t.goal,'')='' AND COALESCE(t.creation_source,'') NOT IN
             ('automation_run','provider_native','synara_mcp','external_mcp')
           AND t.usage_limit_recovery_cancelled_turn_id IS NOT v.turn_id
           AND COALESCE(t.pending_approval_count,0)=0 AND COALESCE(t.pending_user_input_count,0)=0
           AND NOT EXISTS (SELECT 1 FROM projection_pending_interactions i
                           WHERE i.thread_id=t.thread_id AND i.status<>'confirmed')
           AND CASE WHEN m.message_id IS NULL THEN
                 v.pending_message_id GLOB 'turn-resume:*' OR v.pending_message_id GLOB 'resume-quit-resume:*'
               ELSE COALESCE(m.dispatch_origin,'') NOT IN ('agent','agentGateway')
                 AND (COALESCE(m.dispatch_origin,'')<>'automation' OR m.message_id GLOB 'quit-resume:*')
               END
         ORDER BY t.created_at, t.thread_id LIMIT 256"
    ).map_err(|e| err(e.to_string()))?;
    let threads = stmt
        .query_map([], |row| {
            Ok(json!({"threadId": row.get::<_,String>(0)?, "turnId": row.get::<_,String>(1)?}))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|e| err(e.to_string()))?;
    Ok((!threads.is_empty()).then(|| json!({
        "version":1, "recordId":format!("crash:{}",uuid_v4()), "recordedAt":iso_now_ms(),
        "continuationPrompt":"Synara stopped unexpectedly while this task was running. Check the conversation and current workspace state, verify whether pending operations already completed before repeating them, and continue the remaining work. Preserve pending approval and user decisions; ask again when needed.",
        "threads":threads
    })))
}

fn persist_record(path: &std::path::Path, record: &Value) -> Result<(), WsErr> {
    let tmp = path.with_extension(format!("{}.tmp", uuid_v4()));
    std::fs::write(&tmp, format!("{record}\n"))
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(tmp);
            err(format!("persist quit-resume record: {e}"))
        })
}

/// A pending clean quit (including an empty opt-out) takes precedence over crash
/// capture. Retain the claim across interrupted startups until dispatch finishes.
pub fn claim_resume_record() -> Option<Value> {
    let path = PathBuf::from(state_dir()).join("quit-resume.json");
    let claim = claim_path();
    let fresh = match std::fs::rename(&path, &claim) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            eprintln!("Could not claim quit record: {e}");
            return None;
        }
    };
    match std::fs::read(&claim) {
        Ok(bytes) => {
            let record = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
            let time = record["recordedAt"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
            if record["version"] != 1
                || time.is_none()
                || !record["continuationPrompt"].as_str().is_some_and(|prompt| {
                    !prompt.trim().is_empty()
                        && prompt.trim().encode_utf16().count() <= MAX_PROMPT_CHARS
                })
                || !record["recordId"]
                    .as_str()
                    .is_some_and(|id| !id.trim().is_empty())
                || !record["threads"].as_array().is_some_and(|rows| {
                    rows.len() <= 256
                        && rows.iter().all(|row| {
                            row["threadId"]
                                .as_str()
                                .is_some_and(|s| !s.trim().is_empty())
                                && row.get("turnId").is_some_and(|id| {
                                    id.is_null()
                                        || id.as_str().is_some_and(|s| !s.trim().is_empty())
                                })
                        })
                })
            {
                let _ = std::fs::remove_file(claim);
                return None;
            }
            if fresh || time.is_some_and(|t| t >= chrono::Utc::now() - chrono::Duration::hours(24))
            {
                return Some(record);
            }
            let _ = std::fs::remove_file(&claim);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            eprintln!("Could not read quit record: {e}");
            return None;
        }
    }
    let record = crash_record().unwrap_or_else(|e| {
        eprintln!("Could not capture crash recovery: {}", e.0);
        None
    })?;
    if let Err(e) = persist_record(&claim, &record) {
        eprintln!("Using in-memory recovery: {}", e.0);
    }
    Some(record)
}

pub fn consume_quit_resume_record(record: Value) -> usize {
    dispatch_record(record, |command| {
        handle("orchestration.dispatchCommand", command).map(|_| ())
    })
}

fn dispatch_record(record: Value, mut dispatch: impl FnMut(&Value) -> Result<(), WsErr>) -> usize {
    let path = claim_path();
    let Some(record_id) = record["recordId"].as_str() else {
        return 0;
    };
    let continuation = record
        .get("continuationPrompt")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROMPT)
        .trim();
    let threads = record
        .get("threads")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Ok(conn) = open_state_rw() else { return 0 };
    let mut complete = true;
    let mut resumed = 0usize;
    for entry in threads {
        let Some(thread_id) = entry.get("threadId").and_then(Value::as_str) else {
            continue;
        };
        let thread_id = thread_id.trim();
        let turn_id = entry.get("turnId").and_then(Value::as_str).map(str::trim);
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.turn.resume"));
        cmd.insert(
            "commandId".into(),
            json!(format!("quit-resume:{}:{thread_id}", record_id.trim())),
        );
        cmd.insert("threadId".into(), json!(thread_id));
        cmd.insert("continuationPrompt".into(), json!(continuation));
        // The command receipt fingerprints the timestamp too. Reusing it
        // makes partial retries safe after a crash during startup.
        cmd.insert("createdAt".into(), record["recordedAt"].clone());
        cmd.insert(
            "resumePrecondition".into(),
            json!({
                "recordedTurnId": turn_id,
                "recordedAt": record.get("recordedAt").cloned().unwrap_or(Value::Null),
            }),
        );
        let eligible = resume_precondition_violation(&conn, thread_id, &cmd["resumePrecondition"])
            .and_then(|reason| Ok(reason.is_none() && !thread_has_in_flight(&conn, thread_id)?));
        match eligible {
            Ok(false) => continue,
            Err(_) => complete = false,
            Ok(true) => match dispatch(&Value::Object(cmd)) {
                Ok(_) => resumed += 1,
                Err(_) => complete = false,
            },
        }
    }
    if complete {
        let _ = std::fs::remove_file(&path);
    }
    resumed
}

pub(super) fn prepare_quit_resume(payload: &Value) -> Result<Value, WsErr> {
    let thread_ids: Vec<String> = payload
        .get("threadIds")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let continuation_prompt = payload
        .get("continuationPrompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .unwrap_or(DEFAULT_PROMPT);
    if continuation_prompt.encode_utf16().count() > MAX_PROMPT_CHARS {
        return Err(err("Quit continuation prompt exceeds 2000 characters."));
    }
    let now = iso_now_ms();
    let record_id = uuid_v4();
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;

    let mut seen = std::collections::HashSet::new();
    let mut recorded: Vec<(String, Option<String>)> = Vec::new();
    for thread_id in thread_ids {
        if !seen.insert(thread_id.clone()) {
            continue;
        }
        let row: Option<(Option<String>, bool)> = conn
            .query_row(
                "SELECT t.usage_limit_recovery_cancelled_turn_id,
                        COALESCE(s.status='starting' AND t.usage_limit_recovery_cancelled_at >= s.updated_at, 0)
                 FROM projection_threads t
                 LEFT JOIN projection_thread_sessions s ON s.thread_id=t.thread_id
                 WHERE t.thread_id=?1 AND t.deleted_at IS NULL",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let Some((stopped_turn, stopped_during_start)) = row else {
            continue;
        };
        let session: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT status, active_turn_id FROM projection_thread_sessions \
                 WHERE thread_id = ?1",
                params![thread_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let latest = latest_turn(&conn, &thread_id);
        let in_flight = session
            .as_ref()
            .map(|(st, at)| (st != "error" && at.is_some()) || st == "starting" || st == "running")
            .unwrap_or(false)
            || latest
                .as_ref()
                .map(|(_, st, _)| st == "running")
                .unwrap_or(false);
        if !in_flight {
            continue;
        }
        let turn_id = session
            .and_then(|(_, at)| at)
            .or_else(|| latest.and_then(|(tid, st, _)| (st == "running").then_some(tid)));
        if turn_id
            .as_ref()
            .map_or(stopped_during_start, |id| Some(id) == stopped_turn.as_ref())
        {
            continue;
        }
        recorded.push((thread_id, turn_id));
    }

    let resume = payload["resume"] != false;
    let resumable = if resume {
        &recorded[..recorded.len().min(256)]
    } else {
        &[]
    };
    let record = json!({
        "version": 1,
        "recordId": record_id,
        "recordedAt": now,
        "continuationPrompt": continuation_prompt,
        "threads": resumable.iter().map(|(tid, turn)| json!({"threadId": tid, "turnId": turn})).collect::<Vec<_>>(),
    });
    let record_path = PathBuf::from(state_dir()).join("quit-resume.json");
    persist_record(&record_path, &record)?;

    // Best-effort interrupts (upstream: detached, errors only logged).
    for (thread_id, turn_id) in &recorded {
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.turn.interrupt"));
        cmd.insert(
            "commandId".into(),
            json!(format!("quit-resume-interrupt:{record_id}:{thread_id}")),
        );
        cmd.insert("threadId".into(), json!(thread_id));
        if !resume {
            cmd.insert("requestedBy".into(), json!("user"));
        }
        if let Some(t) = turn_id {
            cmd.insert("turnId".into(), json!(t));
        }
        cmd.insert("createdAt".into(), json!(now));
        let _ = handle("orchestration.dispatchCommand", &Value::Object(cmd));
    }

    // 30s abandon sweep: if the quit never completed, drop our own record.
    {
        let path = record_path.clone();
        let rid = record_id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(30));
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if serde_json::from_str::<Value>(raw.trim())
                    .ok()
                    .and_then(|v| {
                        v.get("recordId")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .as_deref()
                    == Some(rid.as_str())
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        });
    }

    Ok(json!({
        "recordedThreadIds": resumable.iter().map(|(tid, _)| tid).collect::<Vec<_>>(),
        "recordedAt": now,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_dispatch_retries_only_eligible_turns_with_stable_receipts() {
        let state = super::super::TestState::new("partial-quit");
        let db = state.conn();
        db.execute_batch(
            "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at)
                VALUES ('p','Imported','/sample','[]',datetime('now'),datetime('now'));
             INSERT INTO projection_threads (thread_id,project_id,title,created_at,updated_at)
                VALUES ('a','p','A',datetime('now'),datetime('now')),
                       ('b','p','B',datetime('now'),datetime('now'));
             INSERT INTO projection_turns(thread_id,turn_id,state,requested_at,checkpoint_files_json)
                VALUES ('a','first','interrupted','2025-01-01T00:00:00Z','[]');"
        ).unwrap();
        let record = json!({
            "version":1, "recordId":"quit", "recordedAt":iso_now_ms(),
            "continuationPrompt":DEFAULT_PROMPT,
            "threads":[{"threadId":"a","turnId":"first"},{"threadId":"b","turnId":null}]
        });
        persist_record(&claim_path(), &record).unwrap();
        let mut failed = Value::Null;
        assert_eq!(
            dispatch_record(claim_resume_record().unwrap(), |command| {
                if command["threadId"] == "a" {
                    db.execute(
                        "UPDATE projection_turns SET state='completed' WHERE thread_id='a'",
                        [],
                    )
                    .unwrap();
                    Ok(())
                } else {
                    failed = command.clone();
                    Err(err("provider temporarily unavailable"))
                }
            }),
            1
        );
        assert!(claim_path().exists());
        assert_eq!(failed["commandId"], "quit-resume:quit:b");
        assert_eq!(failed["createdAt"], record["recordedAt"]);
        assert_eq!(
            dispatch_record(claim_resume_record().unwrap(), |command| {
                assert_eq!(command, &failed);
                Ok(())
            }),
            1
        );
        assert!(!claim_path().exists());
        for change in [
            "UPDATE projection_threads SET archived_at=datetime('now')",
            "UPDATE projection_threads SET archived_at=NULL; UPDATE projection_projects SET deleted_at=datetime('now')",
        ] {
            db.execute_batch(change).unwrap();
            assert_eq!(
                dispatch_record(record.clone(), |_| panic!("unavailable thread")),
                0
            );
        }
        for invalid in [
            json!({"threadId":"a"}),
            json!({"threadId":"b","turnId":" "}),
        ] {
            let mut bad = record.clone();
            bad["threads"] = json!([invalid]);
            persist_record(&claim_path(), &bad).unwrap();
            assert!(claim_resume_record().is_none());
            assert!(!claim_path().exists());
        }
    }

    #[test]
    fn crash_capture_precedes_reconciliation_and_excludes_pending_decisions() {
        let state = super::super::TestState::new("crash-claim");
        let db = state.conn();
        db.execute_batch(
            "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at)
                VALUES ('p','Imported','/sample','[]',datetime('now'),datetime('now'));
             INSERT INTO projection_threads (thread_id,project_id,title,created_at,updated_at)
                VALUES ('t','p','First draft',datetime('now'),datetime('now'));
             INSERT INTO projection_turns(thread_id,turn_id,state,requested_at,started_at,checkpoint_files_json)
                VALUES ('t','turn','running',datetime('now'),datetime('now'),'[]');
             INSERT INTO projection_thread_sessions (thread_id,status,provider_name,active_turn_id,updated_at,runtime_mode)
                VALUES ('t','running','codex','turn',datetime('now'),'approval-required');
             INSERT INTO projection_thread_messages(message_id,thread_id,turn_id,role,text,is_streaming,created_at,updated_at)
                VALUES ('m','t','turn','user','Hello',0,datetime('now'),datetime('now'));
             INSERT INTO projection_pending_interactions(interaction_kind,request_id,thread_id,status,created_at)
                VALUES ('approval','pending','t','pending',datetime('now'));"
        ).unwrap();
        assert!(crash_record().unwrap().is_none());
        db.execute_batch(
            "UPDATE projection_pending_interactions SET status='confirmed';
                          UPDATE projection_thread_messages SET dispatch_origin='automation';",
        )
        .unwrap();
        assert!(crash_record().unwrap().is_none());
        db.execute_batch("UPDATE projection_thread_messages SET dispatch_origin=NULL;")
            .unwrap();
        let mut old = crash_record().unwrap().unwrap();
        old["recordedAt"] = json!("2000-01-01T00:00:00Z");
        persist_record(&claim_path(), &old).unwrap();
        let captured = claim_resume_record().unwrap();
        assert_ne!(captured["recordId"], old["recordId"]);
        assert_eq!(
            captured["threads"],
            json!([{"threadId":"t","turnId":"turn"}])
        );
        db.execute_batch("UPDATE projection_turns SET state='interrupted';")
            .unwrap();
        assert_eq!(claim_resume_record().unwrap(), captured);
        db.execute_batch(
            "UPDATE projection_thread_sessions SET status='stopped', active_turn_id=NULL;
                          ALTER TABLE projection_turns RENAME TO unavailable_turns;",
        )
        .unwrap();
        assert_eq!(consume_quit_resume_record(captured.clone()), 0);
        assert!(claim_path().exists());
        db.execute_batch(
            "ALTER TABLE unavailable_turns RENAME TO projection_turns;
                          UPDATE projection_turns SET state='completed';",
        )
        .unwrap();
        assert_eq!(consume_quit_resume_record(captured), 0);
        assert!(!claim_path().exists());
        persist_record(&claim_path(), &json!({"version": 2})).unwrap();
        assert!(claim_resume_record().is_none());
        assert!(!claim_path().exists());
    }

    #[test]
    fn quit_opt_out_stops_work_but_writes_no_continuation() {
        let state = super::super::TestState::new("quit-opt-out");
        let db = state.conn();
        db.execute_batch(
            "INSERT INTO projection_projects (project_id,title,workspace_root,scripts_json,created_at,updated_at)
                VALUES ('p','Imported','/sample','[]',datetime('now'),datetime('now'));
             INSERT INTO projection_threads (thread_id,project_id,title,created_at,updated_at)
                VALUES ('t','p','First draft',datetime('now'),datetime('now'));
             INSERT INTO projection_turns(thread_id,turn_id,state,requested_at,checkpoint_files_json)
                VALUES ('t','turn','running',datetime('now'),'[]');"
        ).unwrap();
        let path = PathBuf::from(state_dir()).join("quit-resume.json");
        for resume in [true, false] {
            db.execute(
                "UPDATE projection_turns SET state='running' WHERE turn_id='turn'",
                [],
            )
            .unwrap();
            let response =
                prepare_quit_resume(&json!({"threadIds":["t","t"],"resume":resume})).unwrap();
            let record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(
                response["recordedThreadIds"].as_array().unwrap().len(),
                usize::from(resume)
            );
            assert_eq!(
                record["threads"].as_array().unwrap().len(),
                usize::from(resume)
            );
            if resume {
                assert_eq!(record["threads"][0]["turnId"], "turn");
            }
            let stopped: Option<String> = db.query_row(
                "SELECT usage_limit_recovery_cancelled_turn_id FROM projection_threads WHERE thread_id='t'",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(stopped.as_deref(), (!resume).then_some("turn"));
        }
        let record = claim_resume_record().unwrap();
        assert_eq!(record["threads"], json!([]));
        assert_eq!(claim_resume_record().unwrap(), record);
        assert_eq!(consume_quit_resume_record(record), 0);
        assert!(!claim_path().exists());
        assert!(!path.exists());
    }
}
