//! `server.listMcpConnectors` / `server.listMcpConnectorProposals` /
//! `server.getMcpConnectorSetup` — read the connectors document upstream
//! stores as the `mcp-connectors` secret (`secrets/mcp-connectors.bin`,
//! JSON `{version:1, connectors, stdio, proposals, unreadable}`), and report
//! the OAuth callback URL this server answers at `/oauth/mcp/callback`.

mod http;
mod paired;
pub(crate) use paired::handle as handle_ws;
use serde_json::{Value, json};

use crate::todo::{WsErr, state_dir};

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("MCP"))
}

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "server.listMcpConnectors"
            | "server.listMcpConnectorProposals"
            | "server.getMcpConnectorProposal"
            | "server.getMcpConnectorSetup"
            | "server.disconnectMcpConnector"
            | "server.resolveMcpConnectorProposal"
            | "server.connectMcpConnector"
            | "server.completeMcpConnectorAuthorization"
    )
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "server.listMcpConnectors" => Ok(Value::Array(list_connectors()?)),
        "server.listMcpConnectorProposals" => Ok(Value::Array(list_proposals()?)),
        "server.getMcpConnectorSetup" => Ok(json!({
            "redirectUrl": format!("http://127.0.0.1:{}/oauth/mcp/callback", server_port()),
        })),
        "server.connectMcpConnector" => connect(payload),
        "server.completeMcpConnectorAuthorization" => relay_authorization(payload),
        "server.disconnectMcpConnector" => disconnect(payload, true),
        "server.resolveMcpConnectorProposal" => resolve_proposal(payload, true),
        _ => Err(err("unhandled mcp connector tag")),
    }
}

pub fn server_port() -> u16 {
    std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080)
}

// Serialize read/modify/write across WebSocket workers, OAuth callbacks and
// gateway proposals. Readers see either complete version via atomic rename.
static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn document() -> Result<Value, WsErr> {
    let mut doc: Value = match std::fs::read(doc_path()) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| err("Cannot read saved connectors."))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({"version":1}),
        Err(e) => return Err(err(e.to_string())),
    };
    if doc["version"] != 1 {
        return Err(err("Unsupported connector document."));
    }
    for key in ["connectors", "stdio", "proposals"] {
        if doc.get(key).is_none() {
            doc[key] = json!([]);
        }
        if !doc[key].is_array() {
            return Err(err("Malformed connector document."));
        }
    }
    Ok(doc)
}

fn public_connector(entry: &Value) -> Value {
    let mut row = json!({});
    for field in [
        "connectorId",
        "serverName",
        "presetId",
        "name",
        "status",
        "createdAt",
        "updatedAt",
        "authKind",
        "url",
        "command",
        "args",
        "cwd",
        "envKeys",
        "transport",
    ] {
        if let Some(value) = entry.get(field) {
            row[field] = value.clone();
        }
    }
    if entry["command"].is_string() {
        row["transport"] = json!("stdio");
        if let Some(env) = entry["env"].as_object() {
            row["envKeys"] = json!(env.keys().collect::<Vec<_>>());
        }
    } else if let Some(url) = entry["url"].as_str() {
        row["transport"] = json!(if url.starts_with("http://") {
            "local-http"
        } else {
            "remote-http"
        });
        row["usesOwnOAuthApp"] = json!(entry["oauth"]["userClient"] == true);
    }
    row
}

fn public_proposal(entry: &Value) -> Value {
    let mut proposal = entry["proposal"].clone();
    if proposal["threadId"].is_null() {
        proposal["threadId"] = proposal["sourceThreadId"].clone();
    }
    let target = if proposal["action"] == "add" {
        &entry["input"]
    } else {
        &proposal["connector"]
    };
    proposal["connector"] = public_connector(target);
    proposal
}

fn list_connectors() -> Result<Vec<Value>, WsErr> {
    let doc = document()?;
    Ok(["connectors", "stdio"]
        .into_iter()
        .flat_map(|key| doc[key].as_array().into_iter().flatten())
        .map(public_connector)
        .collect())
}

fn list_proposals() -> Result<Vec<Value>, WsErr> {
    Ok(document()?["proposals"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["proposal"].is_object())
        .map(public_proposal)
        .collect())
}

fn doc_path() -> std::path::PathBuf {
    std::path::PathBuf::from(state_dir())
        .join("secrets")
        .join("mcp-connectors.bin")
}

fn write_document(doc: &Value) -> Result<(), WsErr> {
    let text = serde_json::to_string(doc).map_err(|e| err(e.to_string()))?;
    let path = doc_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| err(e.to_string()))?;
    }
    use std::io::Write;
    let temp = path.with_extension(format!("{}.tmp", crate::orchestration_engine::uuid_v4()));
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| err(e.to_string()))?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    written
        .and_then(|_| std::fs::rename(&temp, &path))
        .map_err(|e| {
            let _ = std::fs::remove_file(temp);
            err(e.to_string())
        })
}

/// `server.disconnectMcpConnector` — runtime.ts `disconnect`: a stdio entry
/// is removed first (process teardown is upstream's job; ours owns the doc),
/// otherwise the HTTP connector row is dropped when present. OAuth token
/// revocation is a best-effort network call upstream does after saving;
/// removal itself is the persisted truth. Missing id -> disconnected:false.
fn disconnect(payload: &Value, owner: bool) -> Result<Value, WsErr> {
    let id = payload
        .get("connectorId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if id.is_empty() {
        return Err(WsErr("connectorId is required".into(), Some("VALIDATION")));
    }
    let _guard = WRITER
        .lock()
        .map_err(|_| err("Connector store unavailable."))?;
    let mut doc = document()?;
    let mut removed = false;
    if let Some(list) = doc.get_mut("stdio").and_then(|v| v.as_array_mut()) {
        if !owner && list.iter().any(|r| r["connectorId"] == id) {
            return Err(paired::owner_required());
        }
        let before = list.len();
        list.retain(|e| e.get("connectorId").and_then(|v| v.as_str()) != Some(id.as_str()));
        removed = list.len() < before;
    }
    if !removed {
        if let Some(list) = doc.get_mut("connectors").and_then(|v| v.as_array_mut()) {
            let before = list.len();
            list.retain(|e| e.get("connectorId").and_then(|v| v.as_str()) != Some(id.as_str()));
            removed = list.len() < before;
        }
    }
    if removed {
        write_document(&doc)?;
    }
    Ok(json!({"disconnected": removed}))
}

/// Gateway proposal creation (`synara_add_mcp_connector` /
/// `synara_remove_mcp_connector`): upstream semantics never connect or remove
/// directly — the agent writes a pending proposal and only the user's
/// approval card (resolveMcpConnectorProposal) mutates the document.
pub(crate) fn propose_add(input: &Value, source_thread: Option<&str>) -> Result<Value, WsErr> {
    let _guard = WRITER
        .lock()
        .map_err(|_| err("Connector store unavailable."))?;
    let mut doc = document()?;
    let proposal_id = crate::orchestration_engine::uuid_v4();
    let proposal = json!({
        "proposalId": proposal_id,
        "state": "pending",
        "action": "add",
        "createdAt": crate::todo::iso_now_ms(),
        "sourceThreadId": source_thread,
    });
    let entry = json!({"proposal": proposal.clone(), "input": input});
    let proposals = doc
        .get_mut("proposals")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| err("malformed connectors document"))?;
    proposals.push(entry);
    write_document(&doc)?;
    Ok(json!({"proposal": proposal}))
}

pub(crate) fn propose_remove(
    connector_id: &str,
    source_thread: Option<&str>,
) -> Result<Value, WsErr> {
    let _guard = WRITER
        .lock()
        .map_err(|_| err("Connector store unavailable."))?;
    let mut doc = document()?;
    let connector = doc
        .get("stdio")
        .and_then(|v| v.as_array())
        .into_iter()
        .chain(doc.get("connectors").and_then(|v| v.as_array()).into_iter())
        .flatten()
        .find(|e| e.get("connectorId").and_then(|v| v.as_str()) == Some(connector_id))
        .cloned()
        .ok_or_else(|| err("Connector not found."))?;
    let proposal_id = crate::orchestration_engine::uuid_v4();
    let proposal = json!({
        "proposalId": proposal_id,
        "state": "pending",
        "action": "remove",
        "connector": public_connector(&connector),
        "createdAt": crate::todo::iso_now_ms(),
        "sourceThreadId": source_thread,
    });
    let entry = json!({"proposal": proposal.clone()});
    let proposals = doc
        .get_mut("proposals")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| err("malformed connectors document"))?;
    proposals.push(entry);
    write_document(&doc)?;
    Ok(json!({"proposal": proposal}))
}

/// The approved target comes from the stored proposal. The caller supplies
/// only the decision and optional OAuth client information.
fn resolve_proposal(payload: &Value, owner: bool) -> Result<Value, WsErr> {
    let id = payload
        .get("proposalId")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let resolution = payload
        .get("resolution")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if id.is_empty() || (resolution != "accepted" && resolution != "dismissed") {
        return Err(WsErr(
            "proposalId and resolution (accepted|dismissed) are required".into(),
            Some("VALIDATION"),
        ));
    }
    let _guard = WRITER
        .lock()
        .map_err(|_| err("Connector store unavailable."))?;
    let mut doc = document()?;
    let proposals = doc
        .get_mut("proposals")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| err("malformed connectors document"))?;
    let idx = proposals
        .iter()
        .position(|p| {
            p.pointer("/proposal/proposalId").and_then(|v| v.as_str()) == Some(id.as_str())
        })
        .ok_or_else(|| err("Proposal not found."))?;
    let entry = proposals[idx].clone();
    let mut proposal = public_proposal(&entry);
    if proposal.get("state").and_then(|v| v.as_str()) != Some("pending") {
        return Ok(json!({"proposal": proposal, "authorizationUrl": Value::Null}));
    }
    if resolution == "accepted" {
        let action = proposal
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if action == "remove" {
            let cid = proposal
                .pointer("/connector/connectorId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            for key in ["connectors", "stdio"] {
                if let Some(list) = doc.get_mut(key).and_then(|v| v.as_array_mut()) {
                    list.retain(|e| {
                        e.get("connectorId").and_then(|v| v.as_str()) != Some(cid.as_str())
                    });
                }
            }
        } else if action == "add" {
            let input = &entry["input"];
            if input["command"].is_string() {
                if !owner {
                    return Err(paired::owner_required());
                }
                connect_stdio(&mut doc, input)?;
            } else if input["url"].is_string() {
                // Keep the proposal pending until a successful OAuth callback.
                let mut target = json!({"name":input["name"],"url":input["url"],"proposalId":id});
                for field in ["clientId", "clientSecret"] {
                    if let Some(value) = payload.get(field) {
                        target[field] = value.clone();
                    }
                }
                drop(_guard);
                let mut result = connect_http(target)?;
                if result["authorizationUrl"].is_null() {
                    proposal["state"] = json!("accepted");
                }
                result["proposal"] = proposal;
                return Ok(result);
            } else {
                return Err(err("This proposal cannot be applied."));
            }
        }
    }
    proposal["state"] = json!(resolution);
    if let Some(list) = doc.get_mut("proposals").and_then(|v| v.as_array_mut()) {
        list[idx]["proposal"] = proposal.clone();
    }
    write_document(&doc)?;
    Ok(json!({"proposal": proposal, "authorizationUrl": Value::Null}))
}

/// `mcpConnectorSlug` (packages/shared): lowercase alnum + single
/// underscores, must start with a letter, `synara…` names get `custom_`,
/// max 24 chars.
fn mcp_connector_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut last_us = true;
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_us = false;
        } else if !last_us {
            slug.push('_');
            last_us = true;
        }
    }
    let slug = slug.trim_matches('_').to_string();
    let slug = if !slug
        .chars()
        .next()
        .map(|c| c.is_ascii_lowercase())
        .unwrap_or(false)
    {
        format!("mcp_{}", slug.trim_end_matches('_'))
    } else {
        slug
    };
    let slug = if slug.starts_with("synara") {
        format!("custom_{slug}")
    } else {
        slug
    };
    slug.chars()
        .take(24)
        .collect::<String>()
        .trim_end_matches('_')
        .to_string()
}

/// `uniqueServerName`: `<slug>_connector`, suffixed `_2`, `_3`, ... until free.
fn unique_server_name(doc: &Value, slug: &str) -> String {
    let taken: Vec<String> = ["connectors", "stdio"]
        .iter()
        .flat_map(|k| {
            doc.get(*k)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|e| {
            e.get("serverName")
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .collect();
    let mut candidate = format!("{slug}_connector");
    let mut suffix = 2;
    while taken.iter().any(|t| t == &candidate) {
        candidate = format!("{slug}_{suffix}_connector");
        suffix += 1;
    }
    candidate
}

fn chrono_iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let t = secs % 86400;
    let (y, m, d) = civil(days as i64);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        d,
        t / 3600,
        (t % 3600) / 60,
        t % 60
    )
}

fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Probe a stdio MCP server like upstream's StdioConnectorSessions probe:
/// wait for the matching initialize response before the deadline.
fn probe_stdio(command: &str, args: &[Value], cwd: Option<&str>, env: &Value) -> bool {
    use std::io::{BufRead, Write};
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(command);
    if let Some(vars) = env.as_object() {
        for (key, value) in vars {
            cmd.env(key, value.as_str().unwrap_or_default());
        }
    }
    for arg in args {
        if let Some(a) = arg.as_str() {
            cmd.arg(a);
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    let answered = (|| -> bool {
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return false;
        };
        let init = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "synara-probe", "version": "0.1.0"},
            }
        });
        if stdin
            .write_all(init.to_string().as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .is_err()
        {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Read;
            let reader = std::io::BufReader::new(stdout.take(1024 * 1024));
            let got = reader.lines().map_while(Result::ok).any(|line| {
                serde_json::from_str::<Value>(&line).is_ok_and(|reply| {
                    reply["jsonrpc"] == "2.0"
                        && reply["id"] == 1
                        && reply.get("error").is_none()
                        && reply["result"]["capabilities"].is_object()
                        && reply["result"]["protocolVersion"].is_string()
                })
            });
            let _ = tx.send(got);
        });
        rx.recv_timeout(std::time::Duration::from_secs(8))
            .unwrap_or(false)
    })();
    crate::process_command::terminate_process_tree_id(child.id());
    let _ = child.kill();
    let _ = child.wait();
    answered
}

fn connect_http(mut input: Value) -> Result<Value, WsErr> {
    let url = input["url"]
        .as_str()
        .ok_or_else(|| err("Missing connector URL."))?
        .to_owned();
    let name = input["name"].as_str().unwrap_or("Connector").to_owned();
    let saved = document()?;
    let previous = saved["connectors"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["url"] == url);
    if previous.is_none() && at_limit(&saved) {
        return Err(err("Too many connectors."));
    }
    input["previousId"] = previous.map_or(Value::Null, |row| row["connectorId"].clone());
    input["previousUpdate"] = previous.map_or(Value::Null, |row| row["updatedAt"].clone());
    let existing_oauth = previous.is_some_and(|r| r["oauth"].is_object());
    let status = match http::probe(&url)? {
        http::Probe::Unavailable if url.starts_with("http://") => Some("unreachable"),
        http::Probe::Unavailable => return Err(err("Could not initialize the MCP server.")),
        http::Probe::Open if !existing_oauth => Some("connected"),
        _ => None,
    };
    if let Some(status) = status {
        let connector = save_http(&url, &name, &input, None, status)?;
        return Ok(json!({"authorizationUrl":null,"connector":connector}));
    }
    if let Some(previous) = previous {
        if input["clientId"].is_null() && previous["oauth"]["userClient"] == true {
            input["clientId"] = previous["oauth"]["clientId"].clone();
            input["clientSecret"] = previous["oauth"]["clientSecret"].clone();
        }
    }
    let redirect = format!("http://127.0.0.1:{}/oauth/mcp/callback", server_port());
    let url = crate::mcp_oauth::begin_sign_in(&input, &redirect)?;
    Ok(json!({"authorizationUrl":url,"connector":null}))
}

fn connect(payload: &Value) -> Result<Value, WsErr> {
    if payload.get("command").is_none() {
        let mut input = payload.clone();
        if let Some(obj) = input.as_object_mut() {
            obj.remove("proposalId");
        }
        return connect_http(input);
    }
    let _guard = WRITER
        .lock()
        .map_err(|_| err("Connector store unavailable."))?;
    let mut doc = document()?;
    let connector = connect_stdio(&mut doc, payload)?;
    write_document(&doc)?;
    Ok(json!({"authorizationUrl":null,"connector":connector}))
}

fn at_limit(doc: &Value) -> bool {
    ["stdio", "connectors"]
        .iter()
        .map(|key| doc[*key].as_array().map_or(0, Vec::len))
        .sum::<usize>()
        >= 30
}

fn connect_stdio(doc: &mut Value, payload: &Value) -> Result<Value, WsErr> {
    let command = payload["command"]
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| err("Enter the command."))?;
    let cwd = payload.get("cwd").cloned().unwrap_or(Value::Null);
    let args = payload.get("args").cloned().unwrap_or(json!([]));
    let name = payload
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Connector");
    let env = payload.get("env").cloned().unwrap_or(json!({}));
    let mut env_keys: Vec<String> = env
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    env_keys.sort();

    let args_vec = args
        .as_array()
        .filter(|a| a.iter().all(Value::is_string))
        .ok_or_else(|| err("Arguments must be an array of strings."))?;
    if !env.as_object().is_some_and(|vars| {
        vars.iter()
            .all(|(key, v)| !key.is_empty() && !key.contains(['=', '\0']) && v.is_string())
    }) {
        return Err(err("Environment must map names to strings."));
    }
    let existing_idx = doc.get("stdio").and_then(|v| v.as_array()).and_then(|a| {
        a.iter().position(|e| {
            e["command"] == command
                && e.get("cwd").cloned().unwrap_or(Value::Null) == cwd
                && e.get("args").cloned().unwrap_or(json!([])) == args
        })
    });
    if existing_idx.is_none() && at_limit(doc) {
        return Err(err("Too many connectors."));
    }
    let status = if probe_stdio(command, args_vec, cwd.as_str(), &env) {
        "connected"
    } else {
        "unreachable"
    };
    let (existing_id, existing_name, existing_created) = existing_idx
        .and_then(|ix| doc.pointer(&format!("/stdio/{ix}")).cloned())
        .map(|e| {
            (
                e.get("connectorId")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                e.get("serverName")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                e.get("createdAt")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            )
        })
        .unwrap_or((None, None, None));
    let server_name =
        existing_name.unwrap_or_else(|| unique_server_name(doc, &mcp_connector_slug(name)));
    let now = chrono_iso_now();
    let saved = json!({
        "name": name,
        "command": command,
        "args": args,
        "cwd": cwd,
        "env": env,
        "transport": "stdio",
        "connectorId": existing_id
            .unwrap_or_else(|| format!("mcp_conn_{}", crate::orchestration_engine::uuid_v4())),
        "presetId": Value::Null,
        "serverName": server_name,
        "authKind": "none",
        "status": status,
        "envKeys": env_keys,
        "createdAt": existing_created.unwrap_or_else(|| now.clone()),
        "updatedAt": now,
    });
    let list = doc
        .get_mut("stdio")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| err("malformed connectors document"))?;
    match existing_idx {
        Some(ix) => list[ix] = saved.clone(),
        None => list.push(saved.clone()),
    }
    Ok(public_connector(&saved))
}

/// Both callback transports consume the same single-use authorization.
pub(crate) fn complete_authorization(query: &str) -> Result<Value, WsErr> {
    let (input, tokens) = crate::mcp_oauth::complete_sign_in(query)?;
    let url = input["url"]
        .as_str()
        .ok_or_else(|| err("Missing connector URL."))?;
    let name = input["name"].as_str().unwrap_or("Connector");
    let saved = save_http(url, name, &input, Some(&tokens), "connected")?;
    Ok(json!({"ok":true,"name":saved["name"]}))
}

fn relay_authorization(input: &Value) -> Result<Value, WsErr> {
    let mut callback = reqwest::Url::parse("http://localhost/").unwrap();
    for (key, limit) in [("state", 512), ("code", 4096), ("error", 256)] {
        let Some(value) = input.get(key) else {
            continue;
        };
        let value = value
            .as_str()
            .filter(|s| s.len() <= limit)
            .ok_or_else(|| err("Invalid OAuth callback."))?;
        callback.query_pairs_mut().append_pair(key, value);
    }
    Ok(complete_authorization(callback.query().unwrap_or_default())
        .unwrap_or_else(|error| json!({"ok":false,"title":"Sign-in failed","message":error.0})))
}

fn save_http(
    url: &str,
    name: &str,
    input: &Value,
    tokens: Option<&Value>,
    status: &str,
) -> Result<Value, WsErr> {
    let _guard = WRITER
        .lock()
        .map_err(|_| err("Connector store unavailable."))?;
    let mut doc = document()?;
    if let Some(id) = input["proposalId"].as_str() {
        let pending = doc["proposals"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|p| {
                p["proposal"]["proposalId"] == id
                    && p["proposal"]["action"] == "add"
                    && p["proposal"]["state"] == "pending"
                    && p["input"]["url"] == url
            })
            .ok_or_else(|| err("The connector proposal is no longer pending."))?;
        pending["proposal"]["state"] = json!("accepted");
    }
    let existing = doc["connectors"]
        .as_array()
        .and_then(|rows| rows.iter().position(|r| r["url"] == url));
    // A delayed callback must not undo a disconnect or a later reconnect.
    let current = existing
        .map(|i| &doc["connectors"][i])
        .unwrap_or(&Value::Null);
    if current["connectorId"] != input["previousId"]
        || current["updatedAt"] != input["previousUpdate"]
    {
        return Err(err("The connector changed during sign-in. Start again."));
    }
    if existing.is_none() && at_limit(&doc) {
        return Err(err("Too many connectors."));
    }
    let now = crate::todo::iso_now_ms();
    let index = if let Some(index) = existing {
        index
    } else {
        let server = unique_server_name(&doc, &mcp_connector_slug(name));
        let list = doc["connectors"]
            .as_array_mut()
            .ok_or_else(|| err("Malformed connector list."))?;
        list.push(json!({
            "connectorId":format!("mcpc_{}",crate::orchestration_engine::uuid_v4().replace('-', "")),
            "serverName":server,"name":name,"url":url,"presetId":input["presetId"],
            "headers":input.get("headers").cloned().unwrap_or(json!({})), "createdAt":now,
        }));
        list.len() - 1
    };
    let entry = &mut doc["connectors"][index];
    if let Some(tokens) = tokens {
        entry["oauth"] = json!({
            "accessToken":tokens["access_token"],"refreshToken":tokens["refresh_token"],
            "expiresIn":tokens["expires_in"],"userClient":input["clientId"].is_string(),
            "clientId":input["clientId"],"clientSecret":input["clientSecret"]
        });
    }
    entry["authKind"] = json!(if entry["oauth"].is_object() {
        "oauth"
    } else {
        "none"
    });
    entry["status"] = json!(status);
    entry["updatedAt"] = json!(now);
    let public = public_connector(entry);
    write_document(&doc)?;
    Ok(public)
}
