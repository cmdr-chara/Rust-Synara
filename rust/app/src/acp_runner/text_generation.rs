//! Short-lived, non-interactive ACP sessions for structured text generation.
use super::*;

pub(crate) fn generate_text(
    cwd: &std::path::Path,
    selection: &Value,
    prompt: &str,
    timeout: std::time::Duration,
    cancel: Option<crate::process_command::CliCancellationToken>,
) -> Result<String, WsErr> {
    let driver = selection["provider"]
        .as_str()
        .ok_or_else(|| err("Missing ACP provider"))?;
    let cursor = driver == "cursor";
    if !cursor && driver != "droid" {
        return Err(err("Unsupported ACP text provider"));
    }
    let instance = selection["instanceId"].as_str().unwrap_or(driver);
    let selection = selection.clone();
    let child = spawn_session_reader(driver, Some(instance), Some(cwd))?;
    let params = json!({"cwd":cwd,"mcpServers":[]});
    let prompt = prompt.to_owned();
    with_session_reader(child, timeout, cancel, move |mut rpc| {
        let started = call(&mut rpc, "session/new", params)?;
        let id = started["sessionId"]
            .as_str()
            .ok_or_else(|| err("Missing ACP session"))?;
        let mode = if cursor { "ask" } else { "normal" };
        let set_mode = call(
            &mut rpc,
            "session/set_mode",
            json!({"sessionId":id,"modeId":mode}),
        );
        if cursor {
            set_mode?;
            for option in cursor_session_configuration(id, &selection) {
                call(&mut rpc, "session/set_config_option", option)?;
            }
        } else {
            let mut set = |key: &str, value: &Value| {
                call(
                    &mut rpc,
                    "session/set_config_option",
                    json!({"sessionId":id,"configId":key,"value":value}),
                )
            };
            if set_mode.is_err() {
                set("autonomy_level", &json!("normal"))?;
            }
            set("model", &selection["model"])?;
            if let Some(effort) =
                crate::textgen::model_selection_string_option(&selection, "reasoningEffort")
            {
                set("reasoning_effort", &json!(effort))?;
            }
        }
        read_text(&mut rpc, id, &prompt)
    })
}

// Ordinary chat dispatch can approve provider requests. An auxiliary
// generation may only emit text and must never route events into a chat.
pub(super) fn call(rpc: &mut Rpc, method: &str, params: Value) -> Result<Value, WsErr> {
    exchange(rpc, method, params, None)
}

fn read_text(rpc: &mut Rpc, session: &str, prompt: &str) -> Result<String, WsErr> {
    let mut output = String::new();
    let params = json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]});
    let result = exchange(rpc, "session/prompt", params, Some(&mut output))?;
    if result["stopReason"] != "end_turn" {
        return Err(err("Incomplete ACP generation"));
    }
    Ok(output)
}

fn exchange(
    rpc: &mut Rpc,
    method: &str,
    params: Value,
    mut output: Option<&mut String>,
) -> Result<Value, WsErr> {
    use std::io::Read;
    let request = rpc.next_id;
    rpc.next_id += 1;
    rpc.write_raw(&json!({"jsonrpc":"2.0","id":request,"method":method,"params":params}))?;
    loop {
        let mut line = String::new();
        let count = rpc
            .reader
            .by_ref()
            .take(1_048_577)
            .read_line(&mut line)
            .map_err(|_| err("Failed to read ACP session"))?;
        if count == 0 || count > 1_048_576 {
            return Err(err("Missing or oversized ACP response"));
        }
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if event.get("method").is_some() && event.get("id").is_some() {
            if event["method"] != "session/request_permission" {
                return Err(err("Unexpected request during ACP generation"));
            }
            rpc.write_raw(&json!({"jsonrpc":"2.0","id":event["id"],
                "result":{"outcome":{"outcome":"cancelled"}}}))?;
            continue;
        }
        if event["id"] == request {
            if !event["error"].is_null() || event.get("result").is_none() {
                if method == "session/load" && event["error"]["code"] == -32602 {
                    return Err(err("Unknown Cursor session"));
                }
                return Err(err(format!("ACP {method} failed")));
            }
            return Ok(event["result"].clone());
        }
        let Some(output) = output.as_deref_mut() else {
            continue;
        };
        let update = &event["params"]["update"];
        if event["method"] != "session/update"
            || event["params"]["sessionId"] != params["sessionId"]
            || update["sessionUpdate"] != "agent_message_chunk"
            || update["content"]["type"] != "text"
        {
            continue;
        }
        if let Some(chunk) = update["content"]["text"].as_str() {
            if output.len() + chunk.len() > 1_000_000 {
                return Err(err("ACP generation exceeds the output limit"));
            }
            output.push_str(chunk);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hung_initialization_is_reaped_on_timeout_or_cancellation() {
        for cancelled in [false, true] {
            let child = std::process::Command::new("sleep")
                .arg("30")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let pid = child.id();
            let token = Arc::new(AtomicBool::new(cancelled));
            let error =
                with_session_reader(child, Duration::from_millis(100), Some(token), |_| Ok(()))
                    .unwrap_err();
            assert!(
                error
                    .0
                    .contains(if cancelled { "cancelled" } else { "timed out" })
            );
            // A zombie would still answer signal zero.
            assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
        }
    }
}
