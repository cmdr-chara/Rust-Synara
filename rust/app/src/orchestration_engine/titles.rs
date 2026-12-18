use super::{
    Value, WsErr, default_model_selection_for_provider, err, json,
    model_selection_with_provider_default, open_state_rw, params,
};

fn normalize_title_context_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_title_context_message(value: &str) -> String {
    const MAX_CHARS: usize = 1_200;
    let normalized = normalize_title_context_whitespace(value);
    if normalized.chars().count() <= MAX_CHARS {
        return normalized;
    }
    let head_length = ((MAX_CHARS - 3) as f64 * 0.6).floor() as usize;
    let tail_length = MAX_CHARS - head_length - 3;
    let head: String = normalized.chars().take(head_length).collect();
    let tail_vec: Vec<char> = normalized.chars().collect();
    let tail: String = tail_vec[tail_vec.len().saturating_sub(tail_length)..]
        .iter()
        .collect();
    format!("{head}...{tail}")
}

fn format_title_context_attachment(attachment: &Value) -> String {
    match attachment.get("type").and_then(Value::as_str) {
        Some("assistant-selection") => {
            let selection = normalize_title_context_whitespace(
                attachment.get("text").and_then(Value::as_str).unwrap_or(""),
            );
            if selection.is_empty() {
                "[assistant selection]".to_string()
            } else {
                format!("[assistant selection: {selection}]")
            }
        }
        Some(kind @ ("image" | "file")) => {
            let name = normalize_title_context_whitespace(
                attachment.get("name").and_then(Value::as_str).unwrap_or(""),
            );
            if name.is_empty() {
                format!("[{kind}]")
            } else {
                format!("[{kind}: {name}]")
            }
        }
        _ => String::new(),
    }
}

fn title_context_message_text(text: &str, attachments_json: Option<&str>) -> String {
    let mut parts = Vec::new();
    let normalized = normalize_title_context_whitespace(text);
    if !normalized.is_empty() {
        parts.push(normalized);
    }
    if let Some(attachments_json) = attachments_json {
        if let Ok(Value::Array(attachments)) = serde_json::from_str::<Value>(attachments_json) {
            parts.extend(
                attachments
                    .iter()
                    .map(format_title_context_attachment)
                    .filter(|part| !part.is_empty()),
            );
        }
    }
    parts.join(" ")
}

struct TitleConversationMessage {
    role: String,
    text: String,
}

/// Port of upstream `buildThreadTitleConversationContext`: use durable,
/// non-streaming user/assistant messages, always retain the latest user
/// message, then fit the newest lines under the shared 8k character budget.
fn build_thread_title_conversation_context(
    messages: Vec<(String, String, Option<String>)>,
) -> Option<String> {
    let eligible: Vec<TitleConversationMessage> = messages
        .into_iter()
        .filter(|(role, _, _)| role == "user" || role == "assistant")
        .filter_map(|(role, text, attachments_json)| {
            let text = title_context_message_text(&text, attachments_json.as_deref());
            (!text.is_empty()).then_some(TitleConversationMessage { role, text })
        })
        .collect();
    let latest_user_index = eligible
        .iter()
        .rposition(|message| message.role == "user")?;
    let tail_start = eligible.len().saturating_sub(11);
    let tail_has_user = eligible[tail_start..]
        .iter()
        .any(|message| message.role == "user");
    let candidates: Vec<&TitleConversationMessage> = if tail_has_user {
        eligible
            .iter()
            .skip(eligible.len().saturating_sub(12))
            .collect()
    } else {
        let mut selected = vec![&eligible[latest_user_index]];
        selected.extend(eligible.iter().skip(tail_start));
        selected
    };
    let candidate_lines: Vec<String> = candidates
        .iter()
        .map(|message| {
            format!(
                "{}: {}",
                if message.role == "user" {
                    "User"
                } else {
                    "Assistant"
                },
                truncate_title_context_message(&message.text)
            )
        })
        .collect();
    let required_user_index = candidates
        .iter()
        .rposition(|message| message.role == "user")?;
    let mut selected_indexes = std::collections::HashSet::from([required_user_index]);
    let mut context_length = candidate_lines[required_user_index].encode_utf16().count();
    for index in (0..candidates.len()).rev() {
        if index == required_user_index {
            continue;
        }
        let next_length = context_length + candidate_lines[index].encode_utf16().count() + 1;
        if next_length > 8_000 {
            continue;
        }
        selected_indexes.insert(index);
        context_length = next_length;
    }
    Some(
        candidate_lines
            .iter()
            .enumerate()
            .filter(|(index, _)| selected_indexes.contains(index))
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn claude_thread_textgen_payload(model_selection_json: Option<&str>) -> Value {
    let settings = crate::server_settings::current();
    let thread_selection = model_selection_json
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(|selection| selection.is_object());
    if thread_selection
        .as_ref()
        .and_then(|selection| selection.get("provider"))
        .and_then(Value::as_str)
        == Some("claudeAgent")
    {
        return json!({
            "textGenerationModelSelection": model_selection_with_provider_default(
                thread_selection.as_ref().expect("checked thread selection")
            )
        });
    }

    let configured = settings
        .get("textGenerationModelSelection")
        .filter(|selection| selection.is_object())
        .cloned();
    if configured
        .as_ref()
        .and_then(|selection| selection.get("provider"))
        .and_then(Value::as_str)
        == Some("claudeAgent")
    {
        let selection = model_selection_with_provider_default(
            configured.as_ref().expect("checked configured selection"),
        );
        let instance_id = selection.get("instanceId").and_then(Value::as_str);
        let enabled = crate::provider_instances::resolve_instance(
            &settings,
            instance_id,
            Some("claudeAgent"),
        )
        .map(|instance| instance.enabled)
        .unwrap_or(false);
        if enabled {
            return json!({"textGenerationModelSelection": selection});
        }
    }

    // Transitional Rune fallback: upstream can route git writing to Codex,
    // Cursor, OpenCode, or Droid. Until those text-generation backends exist,
    // keep the historical Claude path available instead of regressing titles.
    json!({
        "textGenerationModelSelection": default_model_selection_for_provider("claudeAgent")
    })
}

/// Port of upstream ProviderCommandReactor.regenerateThreadTitle: build the
/// shared conversation context, generate through the selected text-generation
/// model, reject generic titles, and update only when the title changes.
pub(super) fn regenerate_thread_title(payload: &Value) -> Result<Value, WsErr> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("threadId is required"))?;
    let conn = open_state_rw()?;
    let thread: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT title, archived_at, model_selection_json FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let Some((current_title, archived_at, model_selection_json)) = thread else {
        return Err(err("Thread is unavailable."));
    };
    if archived_at.is_some() {
        return Err(err("Thread is unavailable."));
    }
    let mut stmt = conn
        .prepare(
            "SELECT role, text, attachments_json FROM projection_thread_messages \
             WHERE thread_id = ?1 AND is_streaming = 0 \
             ORDER BY COALESCE(sequence, 0) ASC, created_at ASC, message_id ASC",
        )
        .map_err(|e| err(format!("title context query: {e}")))?;
    let messages: Vec<(String, String, Option<String>)> = stmt
        .query_map(params![thread_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get(2)?))
        })
        .map_err(|e| err(format!("title context rows: {e}")))?
        .filter_map(|r| r.ok())
        .collect();
    let Some(context) = build_thread_title_conversation_context(messages) else {
        return Ok(json!({ "status": "no-context", "title": null }));
    };
    let settings = crate::server_settings::current();
    let max_words = settings
        .get("threadTitleMaxWords")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(6)
        .clamp(3, 8) as usize;
    let prompt = crate::textgen::build_thread_title_prompt(&context, None, true, max_words);
    let schema = json!({
        "type": "object",
        "properties": { "title": { "type": "string" } },
        "required": ["title"],
        "additionalProperties": false,
    });
    let generation_payload = claude_thread_textgen_payload(model_selection_json.as_deref());
    let generated =
        crate::textgen::claude_json_generate_with_payload(&prompt, &schema, &generation_payload)
            .map_err(|e| err(format!("title generation: {}", e.0)))?;
    let title = generated
        .get("title")
        .and_then(Value::as_str)
        .map(|title| crate::textgen::sanitize_generated_thread_title(title, max_words))
        .unwrap_or_default();
    if !crate::textgen::is_usable_generated_thread_title(&title) {
        return Err(err("The generated thread title was empty or generic."));
    }
    if title == current_title {
        return Ok(json!({ "status": "unchanged", "title": title }));
    }
    conn.execute(
        "UPDATE projection_threads SET title = ?2, updated_at = ?3 WHERE thread_id = ?1",
        params![
            thread_id,
            title,
            crate::projects_fileops::iso8601(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            )
        ],
    )
    .map_err(|e| err(format!("title update: {e}")))?;
    Ok(json!({ "status": "renamed", "title": title }))
}

#[cfg(test)]
mod thread_title_context_tests;
