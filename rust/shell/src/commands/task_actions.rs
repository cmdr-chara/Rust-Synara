use super::*;
use crate::tasks::{Action, Request, Todo};

fn can_send(handle: &AppHandle<ShellState>, thread: &str) -> bool {
    let id = thread.to_owned();
    let (tx, rx) = channel();
    handle.update(move |s, _| {
        let allowed = crate::tasks::available_chat(s, &id);
        let _ = tx.send(allowed);
    });
    rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
}

fn delegate(
    client: &Arc<Client>,
    handle: &AppHandle<ShellState>,
    task: &Todo,
    project: &str,
    existing: Option<&str>,
    prompt: &str,
    options: &ThreadOptions,
) -> Result<(), String> {
    if !model_selection_provider_enabled(handle, &options.selection) {
        return Err("The selected provider is disabled.".into());
    }
    let (thread, base) = if let Some(id) = existing {
        if !can_send(handle, id) {
            return Err("Finish the pending message in that chat first.".into());
        }
        let detail = client
            .call_result(
                "orchestration.getThreadDetailSnapshot",
                json!({"threadId":id}),
            )?
            .ok_or("Chat unavailable.")?;
        if detail["thread"]["projectId"] != project {
            return Err("The chat is no longer in this project.".into());
        }
        (
            id.to_owned(),
            detail["thread"]["latestTurn"]["turnId"].clone(),
        )
    } else {
        (
            dispatch_thread_create(client, project, &task.title, None, options)?,
            Value::Null,
        )
    };
    // Claim before dispatch. A lost response cannot identify the winning window.
    let claim = json!({"id":task.id,"threadId":thread,"projectId":project,
        "expectedThreadId":task.thread_id,"expectedProjectId":task.project_id,"delegationBaseTurnId":base});
    match client.call_result_with_chunks("todo.update", claim, |_| {}) {
        Ok(Some(row)) if row["threadId"] == thread => {}
        Err(RpcFailure::Rejected(message)) => {
            if existing.is_none() {
                dispatch_thread_command(client, "thread.delete", &thread)?;
            }
            return Err(message);
        }
        _ => return Err("Task link unconfirmed. Check the chat before retrying.".into()),
    }
    let result = if existing.is_some() && !can_send(handle, &thread) {
        Err(RpcFailure::Rejected(
            "Finish the pending message in that chat first.".into(),
        ))
    } else {
        client.call_result_with_chunks(
            "orchestration.dispatchCommand",
            turn_with_options(&thread, prompt, vec![], options),
            |_| {},
        )
    };
    match result {
        Ok(Some(_)) => Ok(()),
        Err(RpcFailure::Rejected(message)) => {
            client
                .call_result(
                    "todo.update",
                    json!({"id":task.id,"threadId":null,
                "expectedThreadId":thread,"expectedProjectId":project,"projectId":task.project_id}),
                )?
                .ok_or("Unlink unconfirmed.")?;
            if existing.is_none() {
                dispatch_thread_command(client, "thread.delete", &thread)?;
            }
            Err(message)
        }
        _ => Err("Send unconfirmed. Open the linked chat before retrying.".into()),
    }
}

pub(super) fn run(client: &Arc<Client>, handle: &AppHandle<ShellState>, request: Request) {
    let result = match &request.action {
        Action::Create { payload, .. } => client.call_result("todo.create", payload.clone()),
        Action::Update(patch) => client.call_result("todo.update", patch.clone()),
        Action::Delete => client.call_result("todo.delete", json!({"id":request.id})),
        Action::Delegate {
            task,
            project,
            existing,
            prompt,
            options,
        } => delegate(
            client,
            handle,
            task,
            project,
            existing.as_deref(),
            prompt,
            options,
        )
        .map(|_| Some(Value::Null)),
    };
    let result = result.and_then(|v| v.ok_or_else(|| "Task update unconfirmed.".to_owned()));
    handle.update(move |s, tx| request.finish(s, tx, result));
    fetch_todos(client, handle);
}
