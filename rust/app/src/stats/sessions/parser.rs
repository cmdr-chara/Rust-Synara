//! Convert provider transcript events to the accounting records consumed by
//! usageanalyticsstats. Only the usage counters and attribution leave this module.
use serde_json::{Value, json};

fn timestamp(event: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(event["timestamp"].as_str()?)
        .ok()
        .map(|date| date.timestamp_millis())
}

fn text(field: &Value) -> &str {
    field.as_str().unwrap_or_default()
}

fn count(field: &Value) -> u64 {
    field.as_f64().unwrap_or_default() as u64
}

pub(super) fn claude(event: &Value) -> Option<Value> {
    let at = timestamp(event)?;
    let message = &event["message"];
    let cwd = text(&event["cwd"]);
    let uuid = text(&event["uuid"]);
    match text(&event["type"]) {
        "user" => {
            if uuid.is_empty()
                || ["isMeta", "isSidechain", "isCompactSummary"]
                    .iter()
                    .any(|k| event[*k] == true)
            {
                return None;
            }
            let prompt = match &message["content"] {
                Value::String(s) => !s.trim().is_empty(),
                Value::Array(parts) => {
                    parts.iter().any(|part| part["type"] == "text")
                        && !parts.iter().any(|part| part["type"] == "tool_result")
                }
                _ => false,
            };
            return prompt.then(|| {
                json!({"kind":"turn","timestampMs":at,"provider":"claudeAgent",
                "model":"","cwd":cwd,"dedupeKey":format!("prompt:{uuid}")})
            });
        }
        "assistant" if message["usage"].is_object() => {}
        _ => return None,
    }
    let model = text(&message["model"]);
    let failed = event["isApiErrorMessage"] == true;
    if model.is_empty() && !failed {
        return None;
    }
    let id = text(&message["id"]);
    let request = text(&event["requestId"]);
    let key = if !id.is_empty() || !request.is_empty() {
        Some(format!("{id}:{request}"))
    } else {
        (failed && !uuid.is_empty()).then(|| format!("error:{uuid}"))
    };
    let usage = &message["usage"];
    let write = count(&usage["cache_creation_input_tokens"]);
    let hour = count(&usage["cache_creation"]["ephemeral_1h_input_tokens"]).min(write);
    let cost = event["costUSD"]
        .as_f64()
        .filter(|v| *v >= 0.)
        .map(|_| &event["costUSD"]);
    Some(
        json!({"kind":"usage","provider":"claudeAgent","timestampMs":at,"model":model,"cwd":cwd,
        "tokens":{"inputTokens":count(&usage["input_tokens"]),"outputTokens":count(&usage["output_tokens"]),
            "cacheReadTokens":count(&usage["cache_read_input_tokens"]),
            "cacheWrite5mTokens":write-hour,"cacheWrite1hTokens":hour},
        "reportedCostUsd":cost,"fast":usage["speed"]=="fast","failed":failed,"dedupeKey":key}),
    )
}

#[derive(Default)]
pub(super) struct Codex {
    session: Option<String>,
    fork_anchor: Option<i64>,
    model: String,
    cwd: String,
    turn: String,
    ledger: bool,
    last_usage: Value,
}

impl Codex {
    pub(super) fn parse(&mut self, event: &Value) -> Option<Value> {
        let p = &event["payload"];
        if !p.is_object() {
            return None;
        }
        let kind = text(&event["type"]);
        if kind == "session_meta" {
            if self.session.is_none() {
                self.session = Some(
                    p["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .unwrap_or_else(|| text(&p["session_id"]))
                        .to_owned(),
                );
                if self.cwd.is_empty() {
                    self.cwd = text(&p["cwd"]).to_owned();
                }
                if p["forked_from_id"].is_string()
                    || p["parent_thread_id"].is_string()
                    || p["source"]["subagent"]["thread_spawn"]["parent_thread_id"].is_string()
                {
                    self.fork_anchor = timestamp(event);
                }
            }
            return None;
        }
        let context = kind == "turn_context";
        let request = kind == "token_usage_record";
        if !context && !request && p["type"] != "token_count" {
            return None;
        }
        let at = timestamp(event)?;
        if context {
            if let Some(model) = p["model"].as_str() {
                self.model = model.to_owned();
            }
            if let Some(cwd) = p["cwd"].as_str().filter(|s| !s.is_empty()) {
                self.cwd = cwd.to_owned();
            }
        }
        // A newly forked session replays its ancestors before new work starts.
        let copied = self.fork_anchor.is_some_and(|last| at - last < 1000);
        self.fork_anchor = copied.then_some(at);
        if copied && (context || request) {
            return None;
        }
        let turn = text(&p["turn_id"]);
        if context {
            if turn.is_empty() || turn != self.turn {
                self.ledger = false;
            }
            self.turn = turn.to_owned();
            return (!turn.is_empty()).then(|| {
                json!({"kind":"turn","provider":"codex","timestampMs":at,
                "model":self.model,"cwd":self.cwd,"dedupeKey":format!("turn:{turn}")})
            });
        }
        let info = &p["info"];
        let usage = if request {
            &p["usage"]
        } else {
            &info["last_token_usage"]
        };
        let response = text(&p["response_id"]);
        let model = if request && !text(&p["model"]).is_empty() {
            text(&p["model"])
        } else {
            &self.model
        };
        if !usage.is_object() || (model.is_empty() && !copied) || (request && response.is_empty()) {
            return None;
        }
        let input = count(&usage["input_tokens"]);
        let read = count(&usage["cached_input_tokens"]);
        let write = count(&usage["cache_write_input_tokens"]);
        let output = count(&usage["output_tokens"]);
        let total = input.checked_add(output)?;
        if total == 0
            || read.checked_add(write)? > input
            || usage
                .get("total_tokens")
                .is_some_and(|v| v.as_f64() != Some(total as f64))
        {
            return None;
        }
        let key = if request {
            self.ledger = true;
            let id = p["session_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .or(self.session.as_deref())
                .unwrap_or_default();
            Some(json!(["codex", id, response]).to_string())
        } else {
            let cumulative = &info["total_token_usage"]["total_tokens"];
            let signature = if cumulative.is_number() {
                cumulative.clone()
            } else {
                json!([input, read, write, output])
            };
            let replay = self.last_usage == signature;
            self.last_usage = signature;
            if copied || self.ledger || replay {
                return None;
            }
            None
        };
        let mut row = json!({"kind":"usage","provider":"codex","timestampMs":at,"model":model,"cwd":self.cwd,
            "tokens":{"inputTokens":input-read-write,"cacheReadTokens":read,"cacheWrite5mTokens":write,
                "cacheWrite1hTokens":0,"outputTokens":output},
            "reportedCostUsd":null,"fast":false,"failed":false,"dedupeKey":key});
        let turn = if turn.is_empty() { &self.turn } else { turn };
        if !turn.is_empty() {
            row["codexTurnId"] = json!(turn);
        }
        Some(row)
    }
}
