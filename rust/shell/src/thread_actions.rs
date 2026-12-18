use crate::commands::{send, ShellCommand};
use crate::state::ThreadRow;
use crate::{ShellState, TextEdit};
use chrono::{DateTime, Duration, Local, NaiveDateTime, SecondsFormat, Utc};

pub(super) fn timestamp(value: &serde_json::Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp_millis())
}

pub(super) fn unread(s: &ShellState, thread: &ThreadRow) -> bool {
    thread.completed_ms.is_some_and(|completed| {
        s.thread_visits
            .get(&thread.id)
            .is_none_or(|seen| *seen < completed)
    })
}

pub(super) fn mark_unread(s: &mut ShellState, id: &str) {
    #[cfg(target_os = "macos")]
    { s.island.dirty = true; }
    let Some(completed) = s
        .threads
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.completed_ms)
    else {
        return;
    };
    s.thread_visits.insert(id.to_owned(), completed - 1);
    crate::preferences::save_navigation(s);
}

pub(super) fn can_snooze(s: &ShellState, thread: &ThreadRow) -> bool {
    thread.parent_thread_id.is_empty()
        && crate::workspace_sidebar::thread_sidebar_visible(thread)
        && !s
            .projects
            .iter()
            .any(|p| p.id == thread.project_id && matches!(p.kind.as_str(), "group" | "studio"))
}

pub(super) fn open_snooze(s: &mut ShellState, id: String, tx: &mut rune::Tx) {
    let Some(t) = s.threads.iter().find(|t| t.id == id && can_snooze(s, t)) else {
        return;
    };
    let default = t
        .snoozed_until
        .unwrap_or_else(|| Local::now() + Duration::hours(1));
    s.rename_thread = None;
    s.thread_menu = None;
    s.snooze_thread = Some(id);
    set_deadline(s, default);
    tx.focus("rename-input", true);
}

pub(super) fn set_deadline(s: &mut ShellState, deadline: DateTime<Local>) {
    s.rename_input = TextEdit::new(deadline.format("%Y-%m-%d %H:%M").to_string());
}

pub(super) fn deadline(value: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M")
        .ok()?
        .and_local_timezone(Local)
        .earliest()
        .filter(|d| *d > now)
}

pub(super) fn submit_dialog(s: &mut ShellState) {
    if let Some(id) = &s.snooze_thread {
        let Some(until) = deadline(&s.rename_input.text, Local::now()) else {
            return;
        };
        let iso = until
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        send(ShellCommand::SnoozeThread(id.clone(), Some(iso)));
        s.snooze_thread = None;
    } else if let Some(id) = s.rename_thread.take() {
        let title = s.rename_input.text.trim().to_owned();
        if !title.is_empty() {
            if let Some(t) = s.threads.iter_mut().find(|t| t.id == id) {
                t.title = title.clone();
            }
            send(ShellCommand::RenameThread(id, title));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unread_uses_completion_time_without_changing_turn_status() {
        let mut s = ShellState::default();
        s.threads.push(ThreadRow {
            id: "a".into(),
            turn_status: "running".into(),
            ..Default::default()
        });
        mark_unread(&mut s, "a");
        assert!(s.thread_visits.is_empty());
        s.threads[0].completed_ms = Some(12345);
        s.thread_visits.insert("a".into(), 12345);
        assert!(!unread(&s, &s.threads[0]));
        mark_unread(&mut s, "a");
        assert!(unread(&s, &s.threads[0]));
        assert_eq!(s.thread_visits["a"], 12344);
        assert_eq!(s.threads[0].turn_status, "running");
    }
    #[test]
    fn snooze_accepts_only_valid_future_local_times() {
        let now = Local::now();
        assert!(deadline("invalid", now).is_none());
        assert!(deadline("2021-02-31 18:30", now).is_none());
        assert!(deadline(&now.format("%Y-%m-%d %H:%M").to_string(), now).is_none());
        let future = (now + Duration::days(1))
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert!(deadline(&future, now).is_some());
    }
}
