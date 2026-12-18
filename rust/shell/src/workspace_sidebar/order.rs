use super::thread_sidebar_visible;
use crate::state::{ProjectRow, ShellState, ThreadRow};
use crate::thread_actions::{timestamp, unread};
use std::collections::HashMap;

#[derive(Clone, Copy, Default)]
pub(crate) struct Times {
    created: Option<i64>,
    activity: Option<i64>,
}

impl Times {
    pub(crate) fn from_row(row: &serde_json::Value) -> Self {
        let created = timestamp(&row["createdAt"]);
        let activity = timestamp(&row["latestUserMessageAt"])
            .or_else(|| {
                row["messages"]
                    .as_array()?
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .filter_map(|message| timestamp(&message["createdAt"]))
                    .max()
            })
            .or_else(|| timestamp(&row["updatedAt"]))
            .or(created);
        Self { created, activity }
    }

    fn get(self, order: &str) -> Option<i64> {
        if order == "created_at" {
            self.created
        } else {
            self.activity
        }
    }
}

type ThreadKey = (u8, Option<i64>);

#[derive(Default)]
pub(crate) struct State {
    pub(crate) manual: Vec<String>,
    pub(crate) held: HashMap<String, ThreadKey>,
}

fn thread_key(s: &ShellState, thread: &ThreadRow) -> ThreadKey {
    let order = s.general.thread_order;
    let attention =
        order != "created_at" && s.settings_toggles.get("layout-working-top") != Some(&false);
    let rank = if !attention {
        0
    } else if crate::state::turn_active(&thread.turn_status)
        || matches!(thread.session_status.as_str(), "connecting" | "running")
    {
        2
    } else {
        let reminder = thread.reminder_ms.is_some_and(|at| {
            s.thread_visits
                .get(&thread.id)
                .is_none_or(|seen| *seen < at)
        });
        u8::from(reminder || unread(s, thread))
    };
    (rank, thread.sort_times.get(order).max(thread.reminder_ms))
}

pub(super) fn hover(s: &mut ShellState, inside: bool, _: &mut rune::Tx) {
    s.sidebar_order.held.clear();
    if inside {
        s.sidebar_order.held = s
            .threads
            .iter()
            .filter(|t| thread_sidebar_visible(t))
            .map(|t| (t.id.clone(), thread_key(s, t)))
            .collect();
    }
}

pub(crate) fn threads(s: &ShellState) -> Vec<&ThreadRow> {
    let mut rows: Vec<_> = s
        .threads
        .iter()
        .filter(|t| thread_sidebar_visible(t) && t.snoozed_until.is_none())
        .collect();
    rows.sort_by_cached_key(|t| {
        let key = s
            .sidebar_order
            .held
            .get(&t.id)
            .copied()
            .unwrap_or_else(|| thread_key(s, t));
        std::cmp::Reverse((key, t.id.as_str()))
    });
    rows
}

pub(super) fn projects<'a>(s: &'a ShellState, threads: &[&ThreadRow]) -> Vec<&'a ProjectRow> {
    let mut rows: Vec<_> = s
        .projects
        .iter()
        .filter(|p| p.kind == "project" && s.project_in_space(p))
        .collect();
    let order = s.general.project_order;
    if order == "manual" {
        if !s.sidebar_order.manual.is_empty() {
            let positions: HashMap<_, _> = s
                .sidebar_order
                .manual
                .iter()
                .enumerate()
                .map(|(index, id)| (id, index))
                .collect();
            rows.sort_by_key(|p| positions.get(&p.id).copied().unwrap_or(usize::MAX));
        }
        return rows;
    }
    let mut latest = HashMap::<&str, Option<i64>>::new();
    for thread in threads {
        let time = thread.sort_times.get(order).max(thread.reminder_ms);
        let entry = latest.entry(&thread.project_id).or_default();
        *entry = (*entry).max(time);
    }
    rows.sort_by_cached_key(|p| {
        let time = latest
            .get(p.id.as_str())
            .copied()
            .unwrap_or_else(|| p.sort_times.get(order));
        (
            std::cmp::Reverse(time),
            p.name.to_lowercase(),
            p.id.as_str(),
        )
    });
    rows
}

pub(super) struct DragProject(pub String);

pub(super) fn move_project(s: &mut ShellState, source: &str, target: &str) {
    if s.general.project_order != "manual" || source == target {
        return;
    }
    let projects = projects(s, &[]);
    let index = |id: &str| projects.iter().position(|p| p.id == id);
    let (Some(from), Some(to)) = (index(source), index(target)) else {
        return;
    };
    let mut ids: Vec<_> = projects.iter().map(|p| p.id.clone()).collect();
    let moved = ids.remove(from);
    ids.insert(to, moved);
    let visible: std::collections::HashSet<_> = ids.iter().collect();
    s.sidebar_order.manual.retain(|id| !visible.contains(id));
    s.sidebar_order.manual.extend(ids);
    crate::preferences::save_navigation(s);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dragging_a_project_title_moves_only_projects_in_this_space() {
        let mut s = ShellState::default();
        s.tour_step = -1;
        s.onboarding_step = -1;
        s.projects = ["a", "b", "c"]
            .map(|id| ProjectRow {
                id: id.into(),
                name: id.into(),
                kind: "project".into(),
                space_id: (id == "c").then(|| "other".into()),
                ..Default::default()
            })
            .into();
        s.sidebar_order.manual = vec!["a".into(), "c".into(), "b".into()];
        let mut rt = rune::Runtime::new(s, crate::view, (1200., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        rt.frame(0.016);
        let (x, y) = rt.find("proj-toggle-a").unwrap();
        let (u, v) = rt.find("proj-toggle-b").unwrap();
        rt.pointer_down(x, y);
        rt.frame(0.016);
        rt.pointer_move(u, v);
        rt.frame(0.016);
        assert!(rt.is_app_dragging());
        rt.pointer_up(u, v);
        rt.frame(0.016);
        assert_eq!(rt.state.sidebar_order.manual, ["c", "b", "a"]);
        assert!(rt.state.collapsed_projects.is_empty());
        rt.state.general.project_order = "updated_at";
        move_project(&mut rt.state, "a", "b");
        assert_eq!(rt.state.sidebar_order.manual, ["c", "b", "a"]);
    }

    #[test]
    fn working_unseen_and_reminder_priority_hold_during_hover() {
        let mut s = ShellState::default();
        s.threads = (1..=4)
            .map(|i| ThreadRow {
                id: i.to_string(),
                sort_times: Times {
                    created: Some(i),
                    activity: Some(i),
                },
                ..Default::default()
            })
            .collect();
        s.threads[0].turn_status = "running".into();
        s.threads[1].completed_ms = Some(10);
        s.threads[2].reminder_ms = Some(5);
        let ids = |s: &ShellState| threads(s).iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&s), ["1", "3", "2", "4"]);
        let mut rt = rune::Runtime::new(s, crate::view, (1200., 800.), rune::Env::new(true, 1.));
        rt.update(|s, tx| hover(s, true, tx));
        rt.state.threads[0].turn_status = "completed".into();
        assert_eq!(ids(&rt.state), ["1", "3", "2", "4"]);
        rt.update(|s, tx| hover(s, false, tx));
        assert_eq!(ids(&rt.state), ["3", "2", "4", "1"]);
        rt.state.general.thread_order = "created_at";
        assert_eq!(ids(&rt.state), ["3", "4", "2", "1"]);
        rt.state.general.thread_order = "updated_at";
        rt.state
            .settings_toggles
            .insert("layout-working-top".into(), false);
        assert_eq!(ids(&rt.state), ["3", "4", "2", "1"]);
    }
}
