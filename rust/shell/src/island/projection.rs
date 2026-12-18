use crate::{
    commands,
    state::{self, ThreadRow},
    thread_actions, ShellState,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const STATES: [&str; 6] = ["approval", "input", "plan", "working", "failed", "done"];

// Desktop limits are JavaScript string lengths. Keep the ellipsis within the
// limit and never split a surrogate pair at the boundary.
pub(crate) fn chat_text(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.encode_utf16().take(limit + 1).count() <= limit {
        return text.into();
    }
    let mut remaining = limit - 1;
    let mut result = String::new();
    for ch in text.chars() {
        if ch.len_utf16() > remaining {
            break;
        }
        result.push(ch);
        remaining -= ch.len_utf16();
    }
    result.push('…');
    result
}

pub(crate) fn label(text: &str, limit: usize) -> String {
    chat_text(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        limit,
    )
}

pub(super) fn icons() -> Value {
    let mut icons = serde_json::Map::new();
    for provider in [
        "claude",
        "claudeAgent",
        "codex",
        "cursor",
        "grok",
        "pi",
        "omp",
        "droid",
        "devin",
        "commandcode",
    ] {
        let Some(icon) = crate::provider_icons::named(provider) else {
            continue;
        };
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 {0} {0}">{1}</svg>"#,
            icon.view,
            icon.body.replace("currentColor", "#F5F5F5")
        );
        icons.insert(provider.to_string(), Value::String(svg));
    }
    json!({"type":"icons", "icons":icons})
}

fn priority(s: &ShellState, thread: &ThreadRow) -> Option<usize> {
    let can_answer = !matches!(thread.session_status.as_str(), "closed" | "error");
    if can_answer && thread.has_pending_approval {
        Some(0)
    } else if can_answer && thread.has_pending_user_input {
        Some(1)
    } else if thread.session_status == "connecting"
        || (thread.session_status == "running"
            && (thread.turn_status.is_empty() || state::turn_active(&thread.turn_status)))
    {
        Some(3)
    } else if thread.has_actionable_proposed_plan
        && thread.interaction_mode == "plan"
        && thread.completed_ms.is_some()
    {
        Some(2)
    } else if thread.reminder_ms.is_some_and(|at| {
        s.thread_visits
            .get(&thread.id)
            .is_none_or(|seen| *seen < at)
    }) {
        Some(5)
    } else if !thread_actions::unread(s, thread) {
        None
    } else if matches!(thread.turn_status.as_str(), "failed" | "error") {
        Some(4)
    } else {
        Some(5)
    }
}

fn lead(counts: [u32; 4]) -> (&'static str, u32) {
    ["needs-you", "working", "failed", "finished"]
        .into_iter()
        .zip(counts)
        .find(|(_, count)| *count > 0)
        .unwrap_or(("idle", 0))
}

fn row(s: &ShellState, thread: &ThreadRow) -> Value {
    let project = s
        .projects
        .iter()
        .find(|p| p.id == thread.project_id)
        .map(|p| label(&p.name, 60));
    let provider = thread.model_selection["provider"]
        .as_str()
        .unwrap_or(&thread.provider);
    json!({"threadId":thread.id,"title":label(&thread.title, 120),
        "project":project, "provider":label(provider, 60),
        "state":priority(s,thread).map(|index| STATES[index])})
}

pub(super) fn snapshot(s: &ShellState) -> Value {
    let mut counts = [0u32; 4];
    let mut candidates = Vec::new();
    for t in &s.threads {
        if t.snoozed_until.is_some()
            || !t.deleted_at.is_empty()
            || !t.archived_at.is_empty()
            || !t.parent_thread_id.is_empty()
        {
            continue;
        }
        let Some(rank) = priority(s, t) else { continue };
        let group = rank.saturating_sub(2);
        counts[group] = (counts[group] + 1).min(999);
        if !t.id.is_empty() && t.id.encode_utf16().count() <= 256 && !t.title.trim().is_empty() {
            let updated = chrono::DateTime::parse_from_rfc3339(&t.updated_at)
                .map(|at| at.timestamp_millis())
                .unwrap_or_default();
            candidates.push((rank, std::cmp::Reverse(updated), &t.id, t));
        }
    }
    candidates.sort_by_key(|&(rank, updated, id, _)| (rank, updated, id));
    let rows = candidates
        .iter()
        .take(4)
        .map(|(_, _, _, t)| row(s, t))
        .collect::<Vec<_>>();
    let (lead, count) = lead(counts);
    json!({"type":"snapshot","lead":lead,"count":count,"needsYou":counts[0],
        "working":counts[1],"failed":counts[2],"done":counts[3],"rows":rows})
}

pub(super) struct Chat {
    pub id: String,
    pub options: Value,
    pub dirty: bool,
    pub expanded: HashSet<String>,
    header: Value,
    items: Vec<Value>,
    details: HashMap<String, String>,
}

impl Chat {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            options: Value::Null,
            dirty: false,
            expanded: Default::default(),
            header: Value::Null,
            items: vec![],
            details: Default::default(),
        }
    }

    pub fn from_detail(
        s: &ShellState,
        thread: &ThreadRow,
        detail: &Value,
        approval: Option<Value>,
    ) -> Self {
        let mut chat = Self::new(&thread.id);
        chat.header = row(s, thread);
        chat.header["type"] = json!("chat");
        chat.header["approval"] = json!(approval);
        chat.header["working"] = json!(state::thread_is_working(detail));
        let source = &detail["thread"];
        chat.options = json!({"modelSelection":source["modelSelection"],"runtimeMode":source["runtimeMode"],
            "interactionMode":source["interactionMode"]});
        let mut lines = Vec::new();
        for (index, message) in commands::detail_message_rows(detail)
            .into_iter()
            .enumerate()
            .rev()
            .take(120)
        {
            let kind = match message.role.as_str() {
                "assistant" => "assistant",
                "user" => "user",
                _ => "note",
            };
            lines.push((
                message.created_at,
                index,
                json!({"kind":kind,"id":format!("message-{index}"),
                "text":chat_text(&message.body, 4000)}),
            ));
        }
        for (index, tool) in state::detail_tools(detail)
            .into_iter()
            .enumerate()
            .rev()
            .take(120)
        {
            let id = if tool.tool_call_id.is_empty() {
                format!("activity-{index}")
            } else {
                format!("tool-{}", tool.tool_call_id)
            };
            let summary = if tool.label.is_empty() {
                &tool.tool_name
            } else {
                &tool.label
            };
            let mut item = json!({"kind":"tool","id":id,"text":label(summary, 240)});
            if tool.status == "failed" {
                item["failure"] = json!("Failed");
            }
            if tool.status == "inProgress" {
                item["running"] = json!("Running");
            }
            if !tool.command.is_empty() || !tool.output.is_empty() {
                let text = tool
                    .command
                    .chars()
                    .chain(['\n'])
                    .chain(tool.output.chars())
                    .take(8001)
                    .collect::<String>();
                chat.details.insert(id, chat_text(&text, 8000));
            }
            lines.push((tool.created_at, index, item));
        }
        lines.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        chat.items = lines
            .into_iter()
            .rev()
            .take(120)
            .map(|(_, _, item)| item)
            .collect();
        chat.dirty = true;
        chat
    }

    pub fn restore_expansion(&mut self, mut expanded: HashSet<String>) {
        expanded.retain(|id| self.details.contains_key(id));
        self.expanded = expanded;
    }

    pub fn toggle(&mut self, id: &str, open: bool) {
        if !self.details.contains_key(id) {
            return;
        }
        if open {
            self.expanded.insert(id.into());
        } else {
            self.expanded.remove(id);
        }
        self.dirty = true;
    }

    pub fn render(&self) -> Value {
        let mut chat = self.header.clone();
        let mut result = Vec::new();
        let mut remaining = 48000;
        // Keep the most recent rows and leave space for JSON escaping and metadata.
        let mut bytes = 262144usize.saturating_sub(chat.to_string().len() + 256);
        for mut line in self.items.iter().cloned() {
            let id = line["id"].as_str().unwrap_or_default().to_owned();
            let mut group = Vec::new();
            if let Some(text) = self.details.get(&id) {
                let open = self.expanded.contains(&id);
                line["open"] = json!(open);
                if open {
                    group.push(json!({"id":format!("detail-{id}"),"kind":"detail","text":text,"detail":{"format":"code"}}));
                }
            }
            group.push(line);
            let length: usize = group
                .iter()
                .filter_map(|v| v["text"].as_str())
                .map(|t| t.encode_utf16().count())
                .sum();
            let size: usize = group.iter().map(|v| v.to_string().len() + 1).sum();
            if length > remaining || size > bytes || result.len() + group.len() > 120 {
                break;
            }
            remaining -= length;
            bytes -= size;
            result.extend(group);
        }
        result.reverse();
        chat["items"] = Value::Array(result);
        chat
    }
}
