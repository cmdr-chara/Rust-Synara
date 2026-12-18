//! Paired clients see origins and public metadata. Process execution and
//! full connector details belong to the owner on the local host.
use super::{Value, WsErr, err, json, list_connectors, list_proposals};
use reqwest::Url;

pub(super) fn owner_required() -> WsErr {
    WsErr(
        "Manage this connector on the computer running Synara.".into(),
        Some("mcp-connector-owner-approval-required"),
    )
}

fn origin(entry: &Value) -> Option<String> {
    let url = Url::parse(entry["url"].as_str()?).ok()?;
    matches!(url.scheme(), "https" | "http").then(|| url.origin().ascii_serialization())
}

fn redact(entry: &mut Value) {
    if entry["transport"] == "stdio" {
        entry["command"] = json!("hidden");
        entry["args"] = json!([]);
        entry["envKeys"] = json!([]);
        if let Some(row) = entry.as_object_mut() {
            row.remove("cwd");
        }
    } else if entry.is_object() {
        entry["url"] = json!(origin(entry).unwrap_or_else(|| "hidden".into()));
    }
}

fn summary(p: &Value) -> Value {
    let target = &p["connector"];
    let local = target["transport"] == "stdio";
    json!({
        "proposalId":p["proposalId"],"threadId":p.get("threadId").unwrap_or(&p["sourceThreadId"]),
        "action":p["action"],"state":p["state"],"name":target["name"],"presetId":target["presetId"],
        "transport":target["transport"],"origin":origin(target),"authKind":target["authKind"],
        "pairedApprovable":!(local && p["action"]=="add")
    })
}

pub(crate) fn handle(
    tag: &str,
    payload: &Value,
    owner: bool,
    loopback: bool,
) -> Result<Value, WsErr> {
    if tag == "server.getMcpConnectorProposal" {
        return Ok(list_proposals()?
            .iter()
            .find(|p| p["proposalId"] == payload["proposalId"])
            .map(summary)
            .unwrap_or(Value::Null));
    }
    if tag == "server.listMcpConnectors" && !(owner && loopback) {
        let mut rows = list_connectors()?;
        rows.retain(|r| r["transport"] != "stdio" && origin(r).is_some());
        rows.iter_mut().for_each(redact);
        return Ok(Value::Array(rows));
    }
    if owner && !loopback {
        return Err(owner_required());
    }
    if !owner
        && (tag == "server.listMcpConnectorProposals"
            || (tag == "server.connectMcpConnector" && payload.get("command").is_some()))
    {
        return Err(owner_required());
    }
    let mut result = match tag {
        "server.resolveMcpConnectorProposal" => super::resolve_proposal(payload, owner)?,
        "server.disconnectMcpConnector" => super::disconnect(payload, owner)?,
        "server.connectMcpConnector" if payload["connectorId"].is_string() => {
            let saved = list_connectors()?
                .into_iter()
                .find(|r| r["connectorId"] == payload["connectorId"] && r["url"].is_string())
                .ok_or_else(|| err("Connector not found."))?;
            super::connect_http(saved)?
        }
        _ => super::handle(tag, payload)?,
    };
    if !owner {
        if let Some(target) = result.get_mut("connector") {
            redact(target);
        }
        if let Some(target) = result.pointer_mut("/proposal/connector") {
            redact(target);
        }
        if let Some(link) = result["authorizationUrl"].as_str() {
            let url = Url::parse(link).map_err(|_| owner_required())?;
            let typed = tag == "server.connectMcpConnector"
                && payload["url"].is_string()
                && payload["connectorId"].is_null();
            if url.scheme() != "https"
                || url
                    .host_str()
                    .is_none_or(crate::http_security::loopback_host_name)
                || !url.username().is_empty()
                || url.password().is_some()
                || (!typed
                    && url.query_pairs().any(|(key, value)| {
                        key == "resource"
                            && !Url::parse(&value).is_ok_and(|v| {
                                v.as_str() == format!("{}/", v.origin().ascii_serialization())
                            })
                    }))
            {
                return Err(owner_required());
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paired_views_hide_paths_and_local_process_details() {
        let mut web = json!({"url":"https://example.org/private/path?example=1"});
        redact(&mut web);
        assert_eq!(web["url"], "https://example.org");
        let mut process = json!({"transport":"stdio","command":"example","cwd":"folder","args":["one"],"envKeys":["REGION"]});
        assert_eq!(
            summary(&json!({"action":"add","connector":process}))["pairedApprovable"],
            false
        );
        redact(&mut process);
        assert_eq!(
            process,
            json!({"transport":"stdio","command":"hidden","args":[],"envKeys":[]})
        );
        assert!(
            handle(
                "server.connectMcpConnector",
                &json!({"command":"example"}),
                false,
                true
            )
            .is_err()
        );
        assert!(handle("server.listMcpConnectorProposals", &json!({}), true, false).is_err());
    }
}
