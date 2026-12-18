use super::{
    Connection, OptionalExtension, Result, Value, digest, gateway::Grant, json, params, todo,
};
use crate::agent_gateway_synara as agent;
use std::time::{Duration, Instant};

fn runtime(grant: &Grant, environment: &str, mode: &str, computer: bool) -> Result<()> {
    match environment {
        "local" => grant.require("runtime:local")?,
        "worktree" => {}
        _ => return Err("Unsupported environment.".into()),
    }
    match mode {
        "full-access" => grant.require("runtime:full-access")?,
        "approval-required" => {}
        _ => return Err("Unsupported runtime mode.".into()),
    }
    if computer {
        grant.require("computer:control")?;
    }
    Ok(())
}

pub(super) fn create(conn: &Connection, grant: &Grant, args: &Value) -> Result<Value> {
    let project = args["projectId"].as_str().ok_or("Missing project.")?;
    let request = args["requestId"].as_str().ok_or("Missing request ID.")?;
    let environment = args["environment"].as_str().unwrap_or("worktree");
    let mode = args["runtimeMode"].as_str().unwrap_or("approval-required");
    let computer = args["enableComputerControl"] == true;
    let check = || {
        let current = Grant::load(conn, &grant.id, &grant.hash)?;
        current.require("tasks:create")?;
        current.project(project)?;
        runtime(&current, environment, mode, computer)
    };
    check()?;
    let mut target = json!({"provider":args["provider"],"model":args["model"]});
    for key in ["instanceId", "options"] {
        if let Some(value) = args.get(key) {
            target[key] = value.clone();
        }
    }
    let mut spec = json!({"projectId":project,"target":target,"prompt":args["prompt"],"environment":environment,"runtimeMode":mode});
    for key in ["title", "baseRef", "enableComputerControl"] {
        if let Some(value) = args.get(key) {
            spec[key] = value.clone();
        }
    }
    let fingerprint = digest(&spec.to_string());
    let now = todo::iso_now_ms();
    // Claim the id and count capacity under one write lock, then release it
    // before resolving the provider or creating a worktree.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    if let Some((stored,status,result))=tx.query_row(
        "SELECT fingerprint,status,result_json FROM external_mcp_operations WHERE integration_id=?1 AND request_id=?2",
        params![grant.id,request],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?))).optional().map_err(|e|e.to_string())? {
        if stored!=fingerprint {return Err("requestId already used with a different plan.".into());}
        return match result {
            Some(body)=>serde_json::from_str(&body).map_err(|e|e.to_string()),
            None=>Err(format!("The original task is {status}.")),
        };
    }
    if let Some(max) = grant.capacity {
        let busy: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM external_mcp_active_capacity_claims WHERE integration_id=?1",
                [&grant.id],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if busy >= max {
            return Err("The active task limit has been reached.".into());
        }
    }
    let operation = crate::os_random::uuid_v4();
    let key = format!("external-{operation}");
    let thread = agent::deterministic_thread_id(&format!("gateway:{key}"));
    let plan = json!({"requestId":key,"threads":[spec]});
    tx.execute("INSERT INTO external_mcp_operations(operation_id,integration_id,request_id,fingerprint,requested_count,plan_json,status,created_at,updated_at)
        VALUES(?1,?2,?3,?4,1,?5,'dispatching',?6,?6)",params![operation,grant.id,request,fingerprint,plan.to_string(),now]).map_err(|e|e.to_string())?;
    tx.execute("INSERT INTO external_mcp_tasks(integration_id,operation_id,request_id,thread_id,project_id,status,created_at,updated_at)
        VALUES(?1,?2,?3,?4,?5,'planned',?6,?6)",params![grant.id,operation,request,thread,project,now]).map_err(|e|e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    let result = agent::create_external_task(&plan, &check).map(|mut value| {
        value["requestId"] = json!(request);
        value["operationId"] = json!(operation);
        value
    });
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let finished = todo::iso_now_ms();
    let (op_status, task_status) = if result.is_ok() {
        ("completed", "created")
    } else {
        ("failed", "failed")
    };
    tx.execute("UPDATE external_mcp_operations SET status=?2,result_json=?3,updated_at=?4 WHERE operation_id=?1",
        params![operation,op_status,result.as_ref().ok().map(Value::to_string),finished]).map_err(|e|e.to_string())?;
    tx.execute(
        "UPDATE external_mcp_tasks SET status=?2,updated_at=?3 WHERE operation_id=?1",
        params![operation, task_status, finished],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    result
}

fn authorize(conn: &Connection, grant: &Grant, thread: &str) -> Result<()> {
    let (project,owned):(String,bool)=conn.query_row(
        "SELECT project_id, EXISTS(SELECT 1 FROM external_mcp_tasks a WHERE a.thread_id=t.thread_id
         AND a.integration_id=?2 AND a.status='created') FROM projection_threads t
         WHERE thread_id=?1 AND deleted_at IS NULL",params![thread,grant.id],|r|Ok((r.get(0)?,r.get(1)?)))
        .map_err(|_|"Task access denied.")?;
    grant.project(&project)?;
    if !owned {
        grant.require("tasks:read-project")?;
    }
    Ok(())
}

pub(super) fn existing(
    conn: &Connection,
    grant: &Grant,
    tool: &str,
    args: &Value,
) -> Result<Value> {
    let thread = args["threadId"].as_str().ok_or("Missing task.")?;
    authorize(conn, grant, thread)?;
    match tool {
        "synara_wait_for_task" => wait(conn, grant, thread, args),
        "synara_send_message" => send(conn, grant, thread, args),
        "synara_read_task" => read(thread, args),
        _ => Err("Unknown tool.".into()),
    }
}

fn send(conn: &Connection, grant: &Grant, thread: &str, args: &Value) -> Result<Value> {
    let id = match args["requestId"].as_str() {
        Some(request) => digest(&json!([grant.id, thread, request]).to_string()),
        None => crate::os_random::uuid_v4(),
    };
    let command = format!("external:{id}:send");
    let message = format!("external:{id}:message");
    let receipt = json!({"threadId":thread,"messageId":message});
    if agent::accepted_thread_receipt_time(thread, &command).is_some() {
        return Ok(receipt);
    }
    let (env,mode,interaction):(String,String,String)=conn.query_row(
        "SELECT env_mode,runtime_mode,interaction_mode FROM projection_threads
         WHERE thread_id=?1 AND deleted_at IS NULL AND archived_at IS NULL AND parent_thread_id IS NULL",
        [thread],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(|_|"Cannot message archived tasks or subagents.")?;
    let current = Grant::load(conn, &grant.id, &grant.hash)?;
    current.require("tasks:message")?;
    authorize(conn, &current, thread)?;
    runtime(&current, &env, &mode, false)?;
    let turn = json!({"type":"thread.turn.start","threadId":thread,"commandId":command,
        "message":{"messageId":message,"role":"user","text":args["message"],"attachments":[]},
        "dispatchMode":"queue","dispatchOrigin":"agent","runtimeMode":mode,"interactionMode":interaction,"createdAt":todo::iso_now_ms()});
    if let Err(e) = crate::orchestration_engine::handle("orchestration.dispatchCommand", &turn) {
        if agent::accepted_thread_receipt_time(thread, &command).is_none() {
            return Err(e.0);
        }
    }
    Ok(receipt)
}

fn wait(conn: &Connection, grant: &Grant, thread: &str, args: &Value) -> Result<Value> {
    let deadline =
        Instant::now() + Duration::from_millis(args["timeoutMs"].as_u64().unwrap_or(30000));
    let mut run = args["runId"].as_str().map(str::to_owned);
    let mut initial = true;
    loop {
        let current = Grant::load(conn, &grant.id, &grant.hash)?;
        current.require("tasks:wait")?;
        authorize(conn, &current, thread)?;
        let (latest, latest_state, session, last_error): (Option<String>, Option<String>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT p.turn_id,p.state,s.status,s.last_error FROM projection_threads t
                 LEFT JOIN projection_turns p ON p.thread_id=t.thread_id AND p.turn_id IS NOT NULL
                 LEFT JOIN projection_thread_sessions s ON s.thread_id=t.thread_id
                 WHERE t.thread_id=?1 AND t.deleted_at IS NULL
                 ORDER BY p.requested_at DESC, p.turn_id DESC LIMIT 1",
                [thread],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|e| e.to_string())?;
        if initial && args.get("runId").is_none() {
            run = latest.clone();
        }
        // An explicit null waits for a new projection. A pinned turn always
        // takes precedence over a later, unrelated session failure.
        let state = if run.is_some() && run == latest {
            latest_state.unwrap_or_else(|| "pending".into())
        } else if run.is_some() && !initial {
            conn.query_row(
                "SELECT state FROM projection_turns WHERE thread_id=?1 AND turn_id=?2",
                params![thread, run],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| "pending".into())
        } else if run.is_none() {
            match (latest_state.as_deref(), session.as_deref()) {
                (Some("pending" | "running"), _) if initial => "pending".into(),
                (Some("pending" | "running"), _) => {
                    run = latest;
                    latest_state.unwrap()
                }
                (_, Some("error")) => "error".into(),
                (_, Some("interrupted" | "stopped")) => "interrupted".into(),
                _ if initial => "pending".into(),
                _ => {
                    run = latest;
                    latest_state.unwrap_or_else(|| "pending".into())
                }
            }
        } else {
            "pending".into()
        };
        initial = false;
        let terminal = matches!(
            state.as_str(),
            "completed" | "error" | "interrupted" | "failed" | "cancelled"
        );
        if terminal || Instant::now() >= deadline {
            let text = if terminal {
                conn.query_row("SELECT text FROM projection_thread_messages
                WHERE thread_id=?1 AND role='assistant' AND turn_id=?2 ORDER BY created_at DESC LIMIT 1",params![thread,run],|r|r.get::<_,String>(0)).optional().map_err(|e|e.to_string())?
            } else {
                None
            };
            let (summary, truncated) = agent::summarize_wait_thread_text(text.as_deref());
            let error = if state == "error" {
                Some(last_error.as_deref().unwrap_or("Turn failed."))
            } else {
                None
            };
            return Ok(
                json!({"threadId":thread,"runId":run,"state":state,"terminal":terminal,
                "timedOut":!terminal,"summary":summary,"summaryTruncated":truncated,"error":error,
                "readTask":{"tool":"synara_read_task","arguments":{"threadId":thread}}}),
            );
        }
        std::thread::sleep(
            Duration::from_millis(250).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn task_status(t: &Value) -> &'static str {
    match (
        t["session"]["status"].as_str(),
        t["latestTurn"]["state"].as_str(),
    ) {
        _ if t["hasPendingApprovals"] == true => "waiting-for-approval",
        _ if t["hasPendingUserInput"] == true => "waiting-for-user-input",
        (Some("running" | "starting"), _) | (_, Some("running")) => "working",
        (Some("error"), _) | (_, Some("error")) => "error",
        (_, Some("interrupted")) => "interrupted",
        _ => "idle",
    }
}

fn pull_requests(t: &Value) -> Vec<Value> {
    use crate::orchestration_engine::{pr_is_visible, resolve_current_pr_link};
    let Some(links) = t["pullRequests"].as_array() else {
        return Vec::new();
    };
    let current = resolve_current_pr_link(links);
    let mut visible = links
        .iter()
        .filter(|link| pr_is_visible(link))
        .collect::<Vec<_>>();
    visible.sort_by_key(|link| Some(*link) != current.as_ref());
    visible
        .into_iter()
        .map(|link| {
            let pr = &link["pullRequest"];
            json!({"url":pr["url"],"number":pr["number"],"title":pr["title"],"state":pr["state"],
            "isDraft":pr["isDraft"].as_bool().unwrap_or(false),"headBranch":pr["headBranch"],
            "baseBranch":pr["baseBranch"],"source":link["source"]})
        })
        .collect()
}

fn read(thread: &str, args: &Value) -> Result<Value> {
    let snapshot =
        crate::orchestration_snapshot::get_thread_detail_snapshot(args).map_err(|e| e.0)?;
    summarize(thread, &snapshot["thread"], args)
}

fn summarize(thread: &str, t: &Value, args: &Value) -> Result<Value> {
    let messages = t["messages"].as_array().ok_or("Task unavailable.")?;
    let total = messages.len();
    let max = args["maxMessageChars"].as_u64().unwrap_or(1500) as usize;
    let index = args["messageIndex"].as_u64().map(|i| i as usize);
    let limit = if index.is_some() {
        1
    } else {
        args["messageLimit"].as_u64().unwrap_or(20) as usize
    };
    let end = if let Some(i) = index {
        if i >= total || args.get("cursor").is_some() {
            return Err("Invalid message coordinates.".into());
        }
        i + 1
    } else {
        if ["messageId", "messageVersion", "messageOffsetChars"]
            .iter()
            .any(|k| args.get(k).is_some())
        {
            return Err("Message coordinates require messageIndex.".into());
        }
        args["cursor"]
            .as_str()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|n| n.max(0) as usize)
            .unwrap_or(total)
            .min(total)
    };
    let start = end.saturating_sub(limit);
    let mut result = json!({"threadId":thread,"provider":t["modelSelection"]["provider"],"model":t["modelSelection"]["model"],
        "status":task_status(t),"pullRequests":pull_requests(t),
        "goal":t["goal"].as_str().map(str::trim).filter(|s|!s.is_empty()),
        "envMode":t["envMode"].as_str().unwrap_or("local"),
        "sessionStatus":t["session"]["status"],"latestTurnState":t["latestTurn"]["state"],"lastError":t["session"]["lastError"],
        "archived":!t["archivedAt"].is_null(),"totalMessages":total,"effectiveMessageLimit":limit,"effectiveMaxMessageChars":max});
    for field in [
        "projectId",
        "title",
        "parentThreadId",
        "creationSource",
        "branch",
        "worktreePath",
        "createdAt",
        "updatedAt",
    ] {
        result[field] = t[field].clone();
    }
    if index.is_none() && start > 0 {
        result["nextCursor"] = json!(start.to_string());
    }
    let mut rows = Vec::new();
    for (pos, m) in messages.iter().enumerate().take(end).skip(start) {
        let text = m["text"].as_str().unwrap_or_default();
        let units: Vec<_> = text.encode_utf16().collect();
        let version = format!(
            "{}:{}",
            m["updatedAt"].as_str().unwrap_or_default(),
            units.len()
        );
        let offset = args["messageOffsetChars"].as_u64().unwrap_or_default() as usize;
        if offset > 0 && offset >= units.len()
            || (index.is_some()
                && (args["messageId"] != m["id"] || args["messageVersion"] != version))
        {
            return Err("Stale message coordinates. Read the task again.".into());
        }
        if index.is_some() && m["streaming"] == true {
            return Err("Message is still streaming. Retry after it settles.".into());
        }
        let mut stop = (offset + max).min(units.len());
        if stop < units.len() && (0xdc00..=0xdfff).contains(&units[stop]) {
            stop -= 1;
        }
        let mut part = String::from_utf16(&units[offset..stop])
            .map_err(|_| "Offset splits a Unicode character.")?;
        let truncated = stop < units.len();
        if index.is_some() {
            let mut page = json!({"index":pos,"messageId":m["id"],"messageVersion":version,
                "offsetChars":offset,"endOffsetChars":stop,"totalChars":units.len()});
            if truncated {
                page["nextOffsetChars"] = json!(stop);
            }
            result["messagePage"] = page;
        } else if truncated {
            part.push_str(&format!("\n[... truncated {} chars]", units.len() - stop));
        }
        let mut row = json!({"index":pos,"messageId":m["id"],"messageVersion":version,"role":m["role"],
            "text":part,"truncated":truncated,"createdAt":m["createdAt"]});
        if let Some(origin) = m.get("dispatchOrigin") {
            row["dispatchOrigin"] = origin.clone();
        }
        rows.push(row);
    }
    result["messages"] = Value::Array(rows);
    Ok(result)
}
