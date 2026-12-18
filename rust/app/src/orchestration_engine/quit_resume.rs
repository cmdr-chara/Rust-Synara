use super::{
    Map, OptionalExtension, PathBuf, Value, WsErr, cache_reviewed_interrupted_turn, err, handle,
    iso_now_ms, json, latest_turn, open_state_rw, params, state_dir, thread_turn_resume, uuid_v4,
};

/// Crash counterpart of the quit-resume flow: turns orphaned by a hard kill
/// are first settled as interrupted (so the precondition "nothing in flight"
/// holds) and then continued exactly like a clean quit would. Threads whose
/// resume is refused (archived, deleted, no provider, missing workspace) keep
/// the interrupted state, matching upstream's skip reasons.
pub fn resume_orphaned_turns(thread_ids: &[String]) -> usize {
    let now = iso_now_ms();
    let mut resumed = 0usize;
    for thread_id in thread_ids {
        if let Ok(conn) = open_state_rw() {
            if cache_reviewed_interrupted_turn(&conn, thread_id) {
                continue;
            }
        }
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.turn.resume"));
        cmd.insert(
            "commandId".into(),
            json!(format!("crash-resume:{thread_id}")),
        );
        cmd.insert("threadId".into(), json!(thread_id));
        cmd.insert(
            "continuationPrompt".into(),
            json!(
                "Synara restarted while this chat was still running. Continue where you left off."
            ),
        );
        cmd.insert("createdAt".into(), json!(now));
        if thread_turn_resume(&cmd).is_ok() {
            resumed += 1;
        }
    }
    resumed
}

/// Boot-time consumption of the quit-resume record written by
/// `orchestration.prepareQuitResume`: every recorded thread that still
/// satisfies the resume preconditions gets a hidden continuation turn, then
/// the record is deleted so it can never resume twice. Upstream performs the
/// same claim-once dance through claimQuitResumeRecord.
pub fn consume_quit_resume_record() -> usize {
    let path = PathBuf::from(state_dir()).join("quit-resume.json");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return 0;
    };
    let Ok(record) = serde_json::from_str::<Value>(raw.trim()) else {
        let _ = std::fs::remove_file(&path);
        return 0;
    };
    let Some(record_id) = record.get("recordId").and_then(Value::as_str) else {
        let _ = std::fs::remove_file(&path);
        return 0;
    };
    let continuation = record
        .get("continuationPrompt")
        .and_then(Value::as_str)
        .unwrap_or(
            "Synara was closed while this chat was still running. Continue where you left off.",
        )
        .to_string();
    let threads = record
        .get("threads")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let now = iso_now_ms();
    let mut resumed = 0usize;
    for entry in threads {
        let Some(thread_id) = entry.get("threadId").and_then(Value::as_str) else {
            continue;
        };
        let turn_id = entry.get("turnId").and_then(Value::as_str);
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.turn.resume"));
        cmd.insert(
            "commandId".into(),
            json!(format!("quit-resume:{record_id}:{thread_id}")),
        );
        cmd.insert("threadId".into(), json!(thread_id));
        cmd.insert("continuationPrompt".into(), json!(continuation));
        cmd.insert("createdAt".into(), json!(now));
        cmd.insert(
            "resumePrecondition".into(),
            json!({
                "recordedTurnId": turn_id,
                "recordedAt": record.get("recordedAt").cloned().unwrap_or(Value::Null),
            }),
        );
        if thread_turn_resume(&cmd).is_ok() {
            resumed += 1;
        }
    }
    let _ = std::fs::remove_file(&path);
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
        .unwrap_or("")
        .to_string();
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
        let row: Option<(Option<String>,)> = conn
            .query_row(
                "SELECT deleted_at FROM projection_threads WHERE thread_id = ?1",
                params![thread_id],
                |r| Ok((r.get(0)?,)),
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let Some((deleted_at,)) = row else { continue };
        if deleted_at.is_some() {
            continue;
        }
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
        recorded.push((thread_id, turn_id));
    }

    let record = json!({
        "version": 1,
        "recordId": record_id,
        "recordedAt": now,
        "continuationPrompt": continuation_prompt,
        "threads": recorded.iter().map(|(tid, turn)| json!({"threadId": tid, "turnId": turn})).collect::<Vec<_>>(),
    });
    let record_path = PathBuf::from(state_dir()).join("quit-resume.json");
    let tmp_path = record_path.with_extension("json.tmp");
    std::fs::write(&tmp_path, format!("{}\n", record.to_string()))
        .and_then(|_| std::fs::rename(&tmp_path, &record_path))
        .map_err(|e| err(format!("persist quit-resume record: {e}")))?;

    // Best-effort interrupts (upstream: detached, errors only logged).
    for (thread_id, turn_id) in &recorded {
        let mut cmd = Map::new();
        cmd.insert("type".into(), json!("thread.turn.interrupt"));
        cmd.insert(
            "commandId".into(),
            json!(format!("quit-resume-interrupt:{record_id}:{thread_id}")),
        );
        cmd.insert("threadId".into(), json!(thread_id));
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
        "recordedThreadIds": recorded.iter().map(|(tid, _)| tid).collect::<Vec<_>>(),
        "recordedAt": now,
    }))
}
