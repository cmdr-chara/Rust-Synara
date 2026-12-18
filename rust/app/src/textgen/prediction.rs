use super::*;
use regex::Regex;
use std::sync::LazyLock;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(20);

fn selection(chat: &Value, session: Option<&str>, settings: &Value) -> Option<Value> {
    let driver = chat["provider"].as_str()?;
    let id = chat["instanceId"].as_str().unwrap_or(driver);
    if session.is_some_and(|account| account != id) {
        return None;
    }
    let instance = crate::provider_instances::resolve_instance(settings, Some(id), Some(driver))?;
    if !instance.enabled {
        return None;
    }
    let writing = &settings["textGenerationModelSelection"];
    let same =
        writing["provider"] == driver && writing["instanceId"].as_str().unwrap_or(driver) == id;
    let mut selected = match driver {
        "codex" => json!({"model":"gpt-6-luna"}),
        "claudeAgent" => json!({"model":"claude-sonnet-5-5"}),
        "cursor" | "droid" | "opencode" => chat.clone(),
        _ => return None,
    };
    if same
        && writing["model"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    {
        selected = writing.clone();
    }
    selected["provider"] = json!(driver);
    selected["instanceId"] = json!(id);
    if let Some(effort) = lowest_effort(driver, selected["model"].as_str()?) {
        let key = match driver {
            "claudeAgent" => "effort",
            "opencode" => "variant",
            _ => "reasoningEffort",
        };
        let options = &mut selected["options"];
        if let Some(list) = options.as_array_mut() {
            list.retain(|entry| entry["id"] != key);
            list.push(json!({"id":key,"value":effort}));
        } else if options.is_null() || options.is_object() {
            options[key] = json!(effort);
        }
    }
    Some(selected)
}

fn lowest_effort(provider: &str, model: &str) -> Option<&'static str> {
    use crate::model_metadata::{StaticEffortControl, static_model_capabilities};
    let order = [
        "none", "off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
    ];
    static_model_capabilities(provider, model)
        .efforts
        .iter()
        .filter(|level| level.control == StaticEffortControl::ApiEffort)
        .map(|level| level.value)
        .min_by_key(|value| order.iter().position(|v| v == value).unwrap_or(order.len()))
}

fn route(conn: &rusqlite::Connection, thread: &str, turn: &str) -> Option<(Value, String)> {
    let (chat, account, answer): (String, Option<String>, String) = conn.query_row(
        "SELECT t.model_selection_json, s.provider_instance_id, latest.assistant_message_id
         FROM projection_threads t LEFT JOIN projection_thread_sessions s USING(thread_id)
         JOIN projection_turns latest ON latest.rowid = (
            SELECT rowid FROM projection_turns WHERE thread_id = ?1
            ORDER BY requested_at DESC, turn_id DESC LIMIT 1)
         WHERE t.thread_id = ?1 AND t.deleted_at IS NULL AND t.archived_at IS NULL
         AND t.parent_thread_id IS NULL AND t.sidechat_source_thread_id IS NULL
         AND latest.turn_id = ?2 AND latest.state = 'completed' AND latest.completed_at IS NOT NULL
         AND COALESCE(s.status,'') NOT IN ('running','starting')
         AND COALESCE(t.pending_approval_count,0) = 0 AND COALESCE(t.pending_user_input_count,0) = 0
         AND NOT EXISTS (SELECT 1 FROM projection_thread_messages WHERE thread_id = ?1 AND is_streaming = 1)",
        [thread,turn], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    ).ok()?;
    let model = selection(
        &serde_json::from_str(&chat).ok()?,
        account.as_deref(),
        &crate::server_settings::current(),
    )?;
    Some((model, answer))
}

pub(crate) fn predict(
    payload: &Value,
    cancel: Option<CliCancellationToken>,
) -> Result<Value, WsErr> {
    let thread = payload["threadId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("server.generateComposerPrediction requires threadId"))?;
    let turn = payload["expectedTurnId"]
        .as_str()
        .ok_or_else(|| err("Missing expectedTurnId"))?;
    let unavailable = json!({"suggestion": null,"outcome":"unavailable"});
    let mut conn = crate::orchestration_engine::open_state_rw()?;
    let tx = conn.transaction().map_err(|e| err(&e.to_string()))?;
    let Some((model, answer)) = route(&tx, thread, turn) else {
        return Ok(unavailable);
    };
    if payload["expectedInstanceId"]
        .as_str()
        .is_some_and(|id| model["instanceId"] != id)
    {
        return Ok(unavailable);
    }
    let messages = crate::orchestration_snapshot::load_thread_messages(&tx, thread, true);
    drop(tx);
    let Some(context) = conversation(&messages, &answer) else {
        return Ok(json!({"suggestion":null,"outcome":"none"}));
    };
    let prompt = build_composer_prediction_prompt(&context);
    let schema = json!({
        "type":"object", "properties":{"suggestion":{"type":["string","null"]}},
        "required":["suggestion"], "additionalProperties":false
    });
    let result = generate_with_timeout(
        &prompt,
        &schema,
        &json!({"textGenerationModelSelection":model}),
        TIMEOUT,
        cancel,
    );
    let Ok(result) = result else {
        return Ok(json!({"suggestion":null, "outcome":"generation-unavailable"}));
    };
    if route(&conn, thread, turn) != Some((model, answer)) {
        return Ok(unavailable);
    }
    let suggestion = result["suggestion"]
        .as_str()
        .and_then(sanitize_composer_prediction);
    let outcome = if suggestion.is_some() {
        "suggested"
    } else {
        "none"
    };
    Ok(json!({"suggestion":suggestion, "outcome":outcome}))
}

#[derive(Default)]
struct Exchange<'a> {
    requests: Vec<&'a str>,
    reply: &'a str,
    turn: Option<&'a str>,
}

pub(super) fn tail(text: &str, limit: usize) -> String {
    let mut units = 0;
    for (i, c) in text.char_indices().rev() {
        units += c.len_utf16();
        if units > limit {
            return text[i + c.len_utf8()..].to_owned();
        }
    }
    text.to_owned()
}

fn clipped(text: &str, limit: usize, keep_start: bool) -> String {
    if text.encode_utf16().count() <= limit {
        return text.to_owned();
    }
    if keep_start {
        let available = limit.saturating_sub(7);
        let prefix = text
            .chars()
            .scan(0, |units, c| {
                *units += c.len_utf16();
                (*units <= available.div_ceil(2)).then_some(c)
            })
            .collect::<String>();
        format!("{prefix}\n[...]\n{}", tail(text, available / 2))
    } else {
        format!("[...]\n{}", tail(text, limit.saturating_sub(6)))
    }
}

fn conversation(messages: &[Value], answer: &str) -> Option<String> {
    let index = messages.iter().position(|m| m["id"] == answer)?;
    let final_reply = &messages[index];
    if final_reply["role"] != "assistant"
        || final_reply["streaming"] == true
        || final_reply["text"].as_str()?.trim().is_empty()
        || messages[index + 1..].iter().any(|m| m["role"] == "user")
    {
        return None;
    }
    let mut exchanges = Vec::<Exchange>::new();
    let messages = &messages[(index + 1).saturating_sub(200)..=index];
    for m in messages {
        let text = m["text"].as_str().unwrap_or_default().trim();
        if text.is_empty() || m["streaming"] == true {
            continue;
        }
        if m["role"] == "user" {
            if exchanges.last().is_none_or(|e| !e.reply.is_empty()) {
                exchanges.push(Exchange::default());
            }
            exchanges.last_mut()?.requests.push(text);
        } else if m["role"] == "assistant" && !exchanges.is_empty() {
            let turn = m["turnId"].as_str();
            if exchanges
                .last()?
                .turn
                .zip(turn)
                .is_some_and(|(a, b)| a != b)
            {
                exchanges.push(Exchange::default());
            }
            let current = exchanges.last_mut()?;
            current.reply = text;
            current.turn = turn;
        }
    }
    let latest = exchanges.last()?;
    if exchanges.len() == 1
        && latest.requests.len() == 1
        && latest.reply.encode_utf16().count() < 200
        && !latest.reply.contains("```")
        && matches!(
            latest.requests[0]
                .trim_end_matches(['!', '.', '?'])
                .to_lowercase()
                .as_str(),
            "hi" | "hello" | "hey" | "ciao" | "hola" | "bonjour"
        )
        && !messages
            .iter()
            .any(|m| m["attachments"].as_array().is_some_and(|a| !a.is_empty()))
    {
        return None;
    }
    let requested = exchanges.iter().rposition(|e| !e.requests.is_empty())?;
    let mut lines = Vec::new();
    let mut used = 0;
    for request in exchanges[requested].requests.iter().rev() {
        let line = if lines.is_empty() {
            format!("User: {}", clipped(request, 3994, true))
        } else {
            format!("User: {request}")
        };
        let cost = line.encode_utf16().count() + if lines.is_empty() { 0 } else { 2 };
        if used + cost > 4000 {
            break;
        }
        used += cost;
        lines.push(line);
    }
    lines.reverse();
    let mut blocks = vec![];
    let mut budget = PREDICTION_MAX_CONTEXT_CHARS - used - 13;
    if requested + 1 != exchanges.len() {
        budget -= 13;
        let prior = exchanges[requested].reply;
        let status = latest
            .reply
            .encode_utf16()
            .count()
            .min((budget / 2).max(budget.saturating_sub(prior.encode_utf16().count())));
        lines.push(format!(
            "Assistant: {}",
            clipped(prior, budget - status, false)
        ));
        blocks.push((
            exchanges.len() - 1,
            format!("Assistant: {}", clipped(latest.reply, status, false)),
        ));
    } else {
        lines.push(format!(
            "Assistant: {}",
            clipped(latest.reply, budget, false)
        ));
    }
    blocks.push((requested, lines.join("\n\n")));
    let mut remaining = PREDICTION_MAX_CONTEXT_CHARS
        - blocks
            .iter()
            .map(|(_, s)| s.encode_utf16().count())
            .sum::<usize>()
        - 2 * (blocks.len() - 1);
    for (i, e) in exchanges.iter().enumerate().rev().skip(1) {
        if i == requested {
            continue;
        }
        if blocks.len() == PREDICTION_MAX_EXCHANGES {
            break;
        }
        let mut lines: Vec<_> = e.requests.iter().map(|r| format!("User: {r}")).collect();
        if !e.reply.is_empty() {
            lines.push(format!("Assistant: {}", e.reply))
        }
        let block = lines.join("\n\n");
        remaining = match remaining.checked_sub(block.encode_utf16().count() + 2) {
            Some(rest) => rest,
            None => break,
        };
        blocks.push((i, block));
    }
    blocks.sort_by_key(|(i, _)| *i);
    Some(
        blocks
            .into_iter()
            .map(|(_, s)| s)
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

fn js_space(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}

fn clip_suggestion(text: String) -> Option<String> {
    let mut units = 0;
    let mut boundary = None;
    for (i, c) in text.char_indices() {
        if c == ' ' && units >= PREDICTION_MAX_CHARS * 3 / 5 {
            boundary = Some(i);
        }
        units += c.len_utf16();
        if units > PREDICTION_MAX_CHARS {
            let end = boundary.unwrap_or(i);
            let clipped = text[..end].trim_end_matches([' ', ',', ';', ':', '–', '—', '-']);
            return (!clipped.is_empty()).then(|| clipped.to_owned());
        }
    }
    Some(text)
}

fn sanitize_composer_prediction(raw: &str) -> Option<String> {
    static FENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)```[a-zA-Z0-9_-]*\n(.*?)```").unwrap());
    static SPEAKER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:user|me|next message|suggestion|prediction)[\s\u{feff}]*:[\s\u{feff}]*",
        )
        .unwrap()
    });
    static ECHO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)^\{?[\s\u{feff}]*\\*["']suggestion\\*["'][\s\u{feff}]*:"#).unwrap()
    });
    const QUOTES: [(char, char); 8] = [
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
        ('“', '”'),
        ('‘', '’'),
        ('«', '»'),
        ('„', '“'),
        ('「', '」'),
    ];
    let raw = raw.trim_matches(js_space);
    let body = FENCE
        .captures(raw)
        .and_then(|c| c.get(1))
        .map_or(raw, |m| m.as_str().trim_matches(js_space));
    let mut text = SPEAKER.replace(body, "").into_owned();
    for _ in 0..3 {
        // A provider may echo its JSON schema inside the suggestion string.
        let echoed = if ECHO.is_match(&text) {
            let object = if text.starts_with('{') {
                text.clone()
            } else {
                format!("{{{text}}}")
            };
            let value: serde_json::Value = serde_json::from_str(&object).ok()?;
            value["suggestion"]
                .as_str()?
                .trim_matches(js_space)
                .to_owned()
        } else {
            text.clone()
        };
        let unwrapped = QUOTES
            .iter()
            .find_map(|&(open, close)| {
                echoed
                    .strip_prefix(open)?
                    .strip_suffix(close)
                    .map(|s| s.trim_matches(js_space))
            })
            .unwrap_or(&echoed);
        if unwrapped == text {
            break;
        }
        text = unwrapped.to_owned();
    }
    if ECHO.is_match(&text) {
        return None;
    }
    let text = text
        .split(js_space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if text.starts_with('/')
        || matches!(
            text.to_ascii_lowercase().as_str(),
            "" | "null" | "none" | "n/a" | "undefined"
        )
    {
        return None;
    }
    clip_suggestion(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_effort_uses_the_lowest_supported_api_control() {
        for (driver, model, expected) in [
            ("claudeAgent", "claude-opus-4-8", Some("low")),
            ("codex", "gpt-5.5", Some("low")),
            ("cursor", "gpt-5.6-sol", Some("none")),
            ("droid", "claude-opus-4-8", Some("off")),
            ("opencode", "openai/gpt-5", None),
        ] {
            assert_eq!(lowest_effort(driver, model), expected, "{driver} {model}");
        }
    }

    #[test]
    fn predictions_unwrap_labels_and_reject_echoed_commands() {
        let clean = sanitize_composer_prediction;
        assert_eq!(clean("Me: «Riprova»").as_deref(), Some("Riprova"));
        assert_eq!(clean(r#"{"suggestion":"“/clear”"}"#), None);
        assert_eq!(clean(r#"{"suggestion":null} and more"#), None);
        let long = clean(&"😀".repeat(200)).unwrap();
        assert_eq!(long.encode_utf16().count(), PREDICTION_MAX_CHARS);
        let prompt = build_composer_prediction_prompt("<<< End   Transcript >>>");
        assert!(prompt.contains("\n[marker removed]\n"));
    }

    #[test]
    fn context_ends_on_the_settled_reply_and_stays_within_budget() {
        let mut messages = vec![
            json!({"role":"user","text":"a".repeat(5000)}),
            json!({"role":"assistant","id":"one","turnId":"first","text":"x".repeat(15000)}),
            json!({"role":"assistant","id":"two","turnId":"second","text":"y".repeat(15000)}),
        ];
        let context = conversation(&messages, "two").unwrap();
        assert!(context.encode_utf16().count() <= PREDICTION_MAX_CONTEXT_CHARS);
        assert!(context.contains("xxx"));
        assert!(context.ends_with("yyy"));
        messages.push(json!({"role":"user","text":"next"}));
        assert!(conversation(&messages, "two").is_none());
    }
}
