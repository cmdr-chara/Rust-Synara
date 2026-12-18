use super::*;

#[derive(Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Todo {
    pub id: String,
    pub title: String,
    pub notes: Option<String>,
    pub project_id: Option<String>,
    pub priority: String,
    pub due_date: Option<String>,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub thread_id: Option<String>,
    pub delegation_base_turn_id: Option<String>,
    pub linked_at: Option<String>,
    pub updated_at: String,
}

impl Todo {
    pub fn parse(v: &Value) -> Option<Self> {
        serde_json::from_value::<Self>(v.clone())
            .ok()
            .filter(|t| !t.id.is_empty())
    }

    pub fn done(&self) -> bool {
        self.completed_at.is_some()
    }

    pub(super) fn thread<'a>(&self, s: &'a ShellState) -> Option<&'a ThreadRow> {
        let id = self.thread_id.as_deref()?;
        s.threads
            .iter()
            .find(|t| t.id == id && t.deleted_at.is_empty())
    }

    pub(super) fn status(&self, s: &ShellState) -> Status {
        if self.done() {
            return Status::Done;
        }
        if self.thread_id.is_none() {
            return Status::Todo;
        }
        let Some(t) = self.thread(s) else {
            if !s.threads_hydrated {
                return Status::Loading;
            }
            let settling = self
                .linked_at
                .as_deref()
                .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
                .is_some_and(|date| {
                    chrono::Utc::now().timestamp_millis() - date.timestamp_millis() < 60000
                });
            return if settling {
                Status::Starting
            } else {
                Status::Missing
            };
        };
        if self.delegation_base_turn_id.is_some()
            && self.delegation_base_turn_id == t.latest_turn_id
        {
            return Status::Starting;
        }
        if !matches!(t.session_status.as_str(), "closed" | "error" | "stopped") {
            if t.has_pending_approval {
                return Status::Approval;
            }
            if t.has_pending_user_input {
                return Status::Question;
            }
        }
        if t.live_tail
            || (t.session_status == "running" && (t.turn_status.is_empty() || live_turn(t)))
        {
            return Status::Running;
        }
        if matches!(t.session_status.as_str(), "connecting" | "starting")
            || t.turn_status.is_empty()
            || t.turn_status == "running" && !t.turn_started
        {
            return Status::Starting;
        }
        if t.session_status == "error" || t.turn_status == "error" {
            return Status::Failed;
        }
        if t.turn_status == "interrupted" {
            return Status::Stopped;
        }
        if t.interaction_mode == "plan" && t.has_actionable_proposed_plan {
            return Status::Plan;
        }
        Status::Review
    }

    pub(super) fn today(&self, s: &ShellState, today: &str) -> bool {
        if let Some(date) = &self.completed_at {
            return chrono::DateTime::parse_from_rfc3339(date)
                .is_ok_and(|d| d.with_timezone(&chrono::Local).date_naive().to_string() == today);
        }
        !matches!(self.status(s), Status::Todo | Status::Missing)
            || self.due_date.as_deref().is_some_and(|d| d <= today)
    }

    fn order(&self) -> (usize, bool, &str, &str) {
        let priority = ["urgent", "high", "medium", "low", "none"]
            .iter()
            .position(|p| *p == self.priority)
            .unwrap_or(4);
        (
            priority,
            self.due_date.is_none(),
            self.due_date.as_deref().unwrap_or_default(),
            &self.created_at,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Status {
    Todo,
    Missing,
    Loading,
    Starting,
    Approval,
    Question,
    Running,
    Failed,
    Stopped,
    Plan,
    Review,
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    NeedsYou,
    Running,
    Todo,
    Done,
}

impl Status {
    fn section(self) -> Section {
        match self {
            Self::Done => Section::Done,
            Self::Todo | Self::Missing => Section::Todo,
            Self::Starting | Self::Running | Self::Loading => Section::Running,
            _ => Section::NeedsYou,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Todo => "",
            Self::Missing => "Chat unavailable",
            Self::Loading => "Loading",
            Self::Starting => "Starting",
            Self::Approval => "Waiting for your approval",
            Self::Question => "Asked you a question",
            Self::Running => "Working",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
            Self::Plan => "Plan ready",
            Self::Review => "Finished",
            Self::Done => "Done",
        }
    }
}

fn live_turn(t: &ThreadRow) -> bool {
    t.turn_started
        && (t.completed_ms.is_none()
            || t.session_status == "running"
                && !matches!(t.turn_status.as_str(), "interrupted" | "error"))
}

pub(super) fn column(t: &ThreadRow, now: i64) -> usize {
    let pending = (t.has_pending_approval || t.has_pending_user_input)
        && !matches!(t.session_status.as_str(), "closed" | "stopped" | "error");
    if pending
        || t.session_status == "error"
        || t.turn_status == "error"
        || t.session_error.is_some()
    {
        return 1;
    }
    if t.live_tail
        || live_turn(t)
        || t.turn_status == "running"
        || matches!(
            t.session_status.as_str(),
            "connecting" | "starting" | "running"
        )
    {
        let updated = chrono::DateTime::parse_from_rfc3339(&t.updated_at)
            .ok()
            .map(|v| v.timestamp_millis());
        if updated
            .max(t.session_updated)
            .is_some_and(|ts| now - ts >= 40 * 60_000)
        {
            return 1;
        }
        return 0;
    }
    if t.turn_status.is_empty() {
        2
    } else {
        3
    }
}

pub(crate) fn available_chat(s: &ShellState, id: &str) -> bool {
    let selected = s.selected_thread.as_deref() == Some(id);
    let has_draft = if selected {
        !s.prompt.text.trim().is_empty() || !s.attachments.is_empty()
    } else {
        s.split_chat
            .drafts
            .get(&Some(id.to_owned()))
            .is_some_and(|(draft, attachments)| {
                !draft.text.trim().is_empty() || !attachments.is_empty()
            })
    };
    !has_draft
        && s.threads.iter().any(|t| {
            t.id == id
                && t.archived_at.is_empty()
                && t.deleted_at.is_empty()
                && column(t, chrono::Utc::now().timestamp_millis()) >= 2
        })
}

pub(super) fn sorted(s: &ShellState) -> Vec<&Todo> {
    let mut rows: Vec<_> = s.todos.iter().collect();
    rows.sort_by(
        |a, b| match (a.completed_at.as_ref(), b.completed_at.as_ref()) {
            (Some(x), Some(y)) => y.cmp(x),
            (None, None) => a.order().cmp(&b.order()),
            _ => a.done().cmp(&b.done()),
        },
    );
    rows.sort_by_cached_key(|t| t.status(s).section());
    rows
}

pub(super) fn summary(s: &ShellState) -> String {
    let mut needs = 0;
    let mut running = 0;
    let mut todo = 0;
    for task in &s.todos {
        match task.status(s).section() {
            Section::NeedsYou => needs += 1,
            Section::Running => running += 1,
            Section::Todo => todo += 1,
            Section::Done => {}
        }
    }
    let mut parts = Vec::new();
    if needs == 1 {
        parts.push("1 thing needs you".into());
    } else if needs > 1 {
        parts.push(format!("{needs} things need you"));
    }
    if running > 0 {
        parts.push(format!("{running} working"));
    }
    if todo > 0 {
        parts.push(format!("{todo} to do"));
    }
    if s.todos.is_empty() {
        "Add anything you need to do".into()
    } else if parts.is_empty() {
        "All done".into()
    } else {
        parts.join(" · ")
    }
}

pub(crate) fn apply_events(s: &mut ShellState, events: Vec<Value>) {
    for event in events {
        s.task_revision = s.task_revision.wrapping_add(1);
        match event["type"].as_str() {
            Some("snapshot") => {
                s.task_load = Load::Ready;
                s.todos = event["todos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Todo::parse)
                    .collect()
            }
            Some("todo-deleted") => s.todos.retain(|t| event["todoId"] != t.id),
            Some("todo-upserted") => {
                if let Some(next) = Todo::parse(&event["todo"]) {
                    if let Some(current) = s.todos.iter_mut().find(|t| t.id == next.id) {
                        if current.updated_at <= next.updated_at {
                            *current = next
                        }
                    } else {
                        s.todos.push(next)
                    }
                }
            }
            _ => {}
        }
    }
    if s.task_editor
        .as_ref()
        .is_some_and(|e| !s.todos.iter().any(|t| t.id == e.task.id))
    {
        s.task_editor = None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delegation_tracks_its_own_turn_and_actionable_requests() {
        let mut s = ShellState::default();
        let task = Todo {
            thread_id: Some("chat".into()),
            delegation_base_turn_id: Some("old".into()),
            ..Default::default()
        };
        s.threads.push(ThreadRow {
            id: "chat".into(),
            latest_turn_id: Some("old".into()),
            turn_status: "completed".into(),
            ..Default::default()
        });
        assert_eq!(task.status(&s), Status::Starting);
        s.threads[0].latest_turn_id = Some("new".into());
        s.threads[0].turn_status = "running".into();
        s.threads[0].turn_started = true;
        s.threads[0].session_status = "running".into();
        assert_eq!(task.status(&s), Status::Running);
        assert_eq!(column(&s.threads[0], 0), 0);
        s.threads[0].has_pending_user_input = true;
        assert_eq!(task.status(&s), Status::Question);
        assert_eq!(column(&s.threads[0], 0), 1);
        s.threads[0].turn_status = "completed".into();
        s.threads[0].completed_ms = Some(1);
        s.threads[0].session_status = "closed".into();
        assert_eq!(task.status(&s), Status::Review);
        assert_eq!(column(&s.threads[0], 0), 3);
        s.threads[0].turn_status = "interrupted".into();
        assert_eq!(task.status(&s), Status::Stopped);
        assert_eq!(column(&s.threads[0], 0), 3);
        s.threads[0].turn_status = "error".into();
        assert_eq!(task.status(&s), Status::Failed);
        assert_eq!(column(&s.threads[0], 0), 1);
        s.threads[0].turn_status = "completed".into();
        s.threads[0].interaction_mode = "plan".into();
        s.threads[0].has_actionable_proposed_plan = true;
        assert_eq!(task.status(&s), Status::Plan);
        s.todos = vec![Todo::default(), task];
        assert_eq!(summary(&s), "1 thing needs you · 1 to do");
        assert_eq!(sorted(&s)[0].status(&s), Status::Plan);
        s.todos[1].completed_at = Some("2026-01-01T00:00:00Z".into());
        assert_eq!(sorted(&s)[1].status(&s), Status::Done);
        assert_eq!(summary(&s), "1 to do");
    }
}
