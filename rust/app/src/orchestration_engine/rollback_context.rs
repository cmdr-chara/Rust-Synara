use super::{Connection, WsErr, err, params};

/// After rollback the previous provider cursor contains discarded turns.
/// Rebuild context once from the retained projection, never in the saved prompt.
pub(super) fn for_next_turn(
    conn: &Connection,
    thread: &str,
    message: &str,
    prompt: &str,
    turn_sequence: i64,
) -> Result<Option<String>, WsErr> {
    let reset: bool = conn
        .query_row(
            "SELECT COALESCE((SELECT event_type='thread.conversation-rolled-back'
          AND json_extract(payload_json,'$.resetContinuation')=1
          FROM orchestration_events WHERE aggregate_kind='thread' AND stream_id=?1 AND rowid<?2
          AND event_type IN ('thread.conversation-rolled-back','thread.turn-start-requested')
          ORDER BY stream_version DESC LIMIT 1),0)",
            params![thread, turn_sequence],
            |row| row.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    if !reset {
        return Ok(None);
    }
    let (title, branch, path): (String, String, String) = conn.query_row(
        "SELECT title, COALESCE(branch,''), COALESCE(worktree_path,'') FROM projection_threads WHERE thread_id=?1",
        params![thread], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).map_err(|e| err(e.to_string()))?;
    let mut stmt = conn
        .prepare(
            "SELECT role, text FROM projection_thread_messages
         WHERE thread_id=?1 AND role IN ('user','assistant') AND is_streaming=0
          AND message_id<>?2 ORDER BY created_at, message_id",
        )
        .map_err(|e| err(e.to_string()))?;
    let rows = stmt
        .query_map(params![thread, message], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| err(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err(e.to_string()))?;
    let messages = rows
        .iter()
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(role, text)| {
            (
                if role == "assistant" {
                    "Assistant"
                } else {
                    "User"
                },
                text.as_str(),
            )
        })
        .collect::<Vec<_>>();
    let overhead = length(&wrap("", prompt));
    let budget = 120_000usize.saturating_sub(overhead).min(32_000);
    let context = transcript(&title, &branch, &path, &messages, budget);
    Ok((!context.is_empty()).then_some(context))
}

pub(super) fn wrap(context: &str, prompt: &str) -> String {
    format!(
        "<thread_context>\n{context}\n</thread_context>\n\n<latest_user_message>\n{prompt}\n</latest_user_message>"
    )
}

fn length(s: &str) -> usize {
    s.encode_utf16().count()
}

fn truncate(s: &str, limit: usize) -> String {
    if length(s) <= limit {
        return s.to_owned();
    }
    let mut left = limit.saturating_sub(3);
    for (offset, ch) in s.char_indices() {
        if left < ch.len_utf16() {
            return format!("{}...", s[..offset].trim_end());
        }
        left -= ch.len_utf16();
    }
    s.to_owned()
}

fn header(omitted: usize) -> String {
    if omitted == 0 {
        return "Earlier conversation summary:".into();
    }
    let noun = if omitted == 1 { "message" } else { "messages" };
    format!(
        "Earlier conversation summary ({omitted} older {noun} omitted to fit the context budget):"
    )
}

fn render(role: &str, body: &str, earlier: bool) -> String {
    let mut normalized = String::new();
    for ch in body.chars() {
        if ch == '\n' {
            normalized.truncate(normalized.trim_end().len());
        }
        normalized.push(ch);
    }
    if earlier {
        format!("- {role}: {}", truncate(normalized.trim(), 320))
    } else {
        format!("{role}:\n{}", truncate(normalized.trim(), 2400))
    }
}

fn transcript(
    title: &str,
    branch: &str,
    worktree_path: &str,
    messages: &[(&str, &str)],
    budget: usize,
) -> String {
    if messages.is_empty() || budget == 0 {
        return String::new();
    }
    let mut sections = vec![
        "This provider session may have been restarted without native conversation state. Use this prior Synara transcript as context for the latest user message.".into(),
        format!("Original conversation title: {title}"),
    ];
    if !branch.is_empty() {
        sections.push(format!("Git branch: {branch}"));
    }
    if !worktree_path.is_empty() {
        sections.push(format!("Worktree path: {worktree_path}"));
    }
    let (earlier, recent) = messages.split_at(messages.len().saturating_sub(6));
    let mut last = String::from("Most recent imported messages:\n");
    last.push_str(
        &recent
            .iter()
            .map(|(role, body)| render(role, body, false))
            .collect::<Vec<_>>()
            .join("\n\n"),
    );
    if !earlier.is_empty() {
        let reserved = sections.iter().map(|s| length(s) + 2).sum::<usize>()
            + length(&last)
            + 2
            + length(&header(earlier.len()))
            + 1;
        let mut remaining = budget.saturating_sub(reserved);
        let mut summary = Vec::new();
        for (role, body) in earlier.iter().rev() {
            let line = render(role, body, true);
            let size = length(&line) + 1;
            if size > remaining {
                break;
            }
            remaining -= size;
            summary.push(line);
        }
        summary.push(header(earlier.len() - summary.len()));
        summary.reverse();
        sections.push(summary.join("\n"));
    }
    sections.push(last);
    truncate(sections.join("\n\n").trim(), budget)
}
