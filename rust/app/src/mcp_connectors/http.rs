use super::{Value, WsErr, err, json};
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

pub(super) enum Probe {
    Open,
    OAuth,
    Unavailable,
}

fn initialized(reply: &Value) -> bool {
    let result = &reply["result"];
    reply["jsonrpc"] == "2.0"
        && reply["id"] == 0
        && reply.get("error").is_none()
        && result["protocolVersion"].is_string()
        && result["capabilities"].is_object()
        && result["serverInfo"]["name"].is_string()
        && result["serverInfo"]["version"].is_string()
}

fn read_reply(response: impl Read, event_stream: bool) -> Option<Value> {
    let limited = response.take(1024 * 1024);
    if !event_stream {
        return serde_json::from_reader(limited).ok();
    }
    let mut data = String::new();
    for line in BufReader::new(limited).lines().map_while(Result::ok) {
        if let Some(value) = line.strip_prefix("data:") {
            data.push_str(value.trim_start());
            data.push('\n');
        } else if line.is_empty() {
            if let Ok(reply) = serde_json::from_str::<Value>(&data) {
                if reply["id"] == 0 {
                    return Some(reply);
                }
            }
            data.clear();
        }
    }
    serde_json::from_str(&data).ok()
}

pub(super) fn probe(url: &str) -> Result<Probe, WsErr> {
    crate::mcp_oauth::endpoint_origin(url)?;
    let local = url.starts_with("http://");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(if local { 2 } else { 20 }))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| err("Could not initialize connector client."))?;
    let body = json!({
        "jsonrpc":"2.0","id":0,"method":"initialize",
        "params":{"protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"Synara","version":env!("CARGO_PKG_VERSION")}}
    });
    let response = client
        .post(url)
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send();
    let Ok(response) = response else {
        return Ok(Probe::Unavailable);
    };
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Ok(Probe::OAuth);
    }
    if !response.status().is_success() {
        return Ok(Probe::Unavailable);
    }
    let session = response.headers().get("mcp-session-id").cloned();
    let kind = response
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let reply = match kind.as_str() {
        "application/json" => read_reply(response, false),
        "text/event-stream" => read_reply(response, true),
        _ => None,
    };
    if let Some(id) = session {
        let _ = client
            .delete(url)
            .header("mcp-session-id", id)
            .timeout(Duration::from_secs(2))
            .send();
    }
    Ok(if reply.as_ref().is_some_and(initialized) {
        Probe::Open
    } else {
        Probe::Unavailable
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_stream_skips_progress_and_stops_at_the_initialize_response() {
        let response = json!({"jsonrpc":"2.0","id":0,"result":{
            "protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"example","version":"1"}
        }});
        let data = format!(
            ": ready\r\ndata: {{\"method\":\"notifications/progress\"}}\r\n\r\ndata: {response}\n\ndata: ignored\n"
        );
        let reply = read_reply(data.as_bytes(), true).unwrap();
        assert!(initialized(&reply));
        assert!(!initialized(&json!({"id":0,"result":{}})));
        assert!(!initialized(
            &json!({"error":null,"jsonrpc":"2.0","id":0,"result":response["result"]})
        ));
    }
}
