use super::*;
use crate::state::{ProjectRow, ThreadRow};
use crate::ws_client::Client;
use rune::{AppHandle, PopupItem, PopupMenu};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct Directory {
    pub(super) work: work::Work,
    summaries: HashMap<String, Value>,
    mates: HashSet<String>,
    loading: bool,
    refreshing: bool,
    next_refresh: f64,
    restore: bool,
    error: Option<String>,
}

pub(crate) enum Request {
    Refresh,
    Change(&'static str, Value),
}

pub(crate) fn enabled(s: &ShellState) -> bool {
    s.settings_toggles.get("layout-sect-hubs") != Some(&false)
}

pub(super) fn projects(s: &ShellState) -> impl Iterator<Item = &ProjectRow> {
    s.projects.iter().filter(|p| {
        let root = match p.kind.as_str() {
            "studio" => &s.studio_workspace_root,
            "group" => &s.groups_workspace_root,
            _ => return false,
        };
        !s.hubs.mates.contains(&p.id)
            && !p
                .id
                .strip_prefix("bot-")
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            && (root.is_empty() || crate::workspace_root_within(&p.root, root))
    })
}

pub(super) fn contains(summary: &Value, field: &str, id: &str) -> bool {
    summary[field]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|v| v == id))
}

impl Directory {
    pub(super) fn summary(&self, id: &str) -> &Value {
        self.summaries.get(id).unwrap_or(&Value::Null)
    }

    pub(super) fn loading(&self) -> bool {
        self.loading
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn includes(&self, project: &ProjectRow, thread: &ThreadRow) -> bool {
        project.id == thread.project_id
            || contains(self.summary(&project.id), "memberThreadIds", &thread.id)
    }
}

pub(crate) fn route(s: &mut ShellState, thread: &str) {
    if !enabled(s) || s.sidebar_mode == "spaces" {
        return;
    }
    let Some(row) = s.threads.iter().find(|t| t.id == thread) else {
        return;
    };
    if projects(s).any(|p| s.hubs.includes(p, row)) {
        if s.sidebar_mode != "hubs" {
            s.sidebar_mode = "hubs".into();
            refresh(s, false);
        }
    } else if s.sidebar_mode == "hubs" {
        s.sidebar_mode = "home".into();
    }
}

fn landing(s: &ShellState) -> Option<String> {
    let visible: Vec<_> = projects(s)
        .filter(|p| s.hubs.summary(&p.id)["archivedAt"].is_null())
        .collect();
    let mut threads = crate::workspace_sidebar::order::threads(s)
        .into_iter()
        .filter(|t| visible.iter().any(|p| s.hubs.includes(p, t)));
    let latest = threads.next()?;
    Some(
        std::iter::once(latest)
            .chain(threads)
            .max_by_key(|t| {
                (
                    s.selected_thread.as_ref() == Some(&t.id),
                    s.thread_visits.get(&t.id),
                    t.id == latest.id,
                )
            })
            .unwrap_or(latest)
            .id
            .clone(),
    )
}

pub(crate) fn refresh(s: &mut ShellState, restore: bool) {
    s.hubs.restore = restore;
    s.hubs.loading = true;
    s.hubs.error = None;
    if !s.hubs.refreshing {
        s.hubs.refreshing = true;
        commands::send(ShellCommand::Hubs(Request::Refresh));
    }
}

pub(crate) fn disconnect(s: &mut ShellState) {
    s.hubs.work.disconnect();
    s.hubs.refreshing = false;
    s.hubs.loading = false;
    s.hubs.next_refresh = 0.;
    if s.sidebar_mode == "hubs" {
        s.hubs.error = Some("Server disconnected.".into());
    }
}

pub(crate) fn poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    work::sync(s, clock, tx);
    // The directory and the orchestration snapshot can arrive in either order.
    // Keep the request until the matching conversation arrives or we leave.
    if s.surface != "hubs" || s.hub_form.open || !enabled(s) {
        s.hubs.restore = false;
    }
    if s.hubs.restore && !s.hubs.loading && s.hubs.error.is_none() {
        if let Some(id) = landing(s) {
            s.hubs.restore = false;
            commands::open_thread(s, id, tx);
            return true;
        }
    }
    // projectAgent.subscribe covers one project. Refresh the compact list once
    // for all visible hubs, including changes made in other windows.
    if s.sidebar_mode != "hubs"
        || !matches!(s.surface.as_str(), "chat" | "hubs")
        || s.hubs.refreshing
        || !enabled(s)
    {
        return false;
    }
    if clock >= s.hubs.next_refresh {
        if commands::shared_client().is_none() {
            return false;
        }
        s.hubs.next_refresh = clock + 3.;
        s.hubs.refreshing = true;
        commands::send(ShellCommand::Hubs(Request::Refresh));
    }
    tx.wake_after(std::time::Duration::from_secs_f64(
        s.hubs.next_refresh - clock,
    ));
    false
}

pub(crate) fn execute(
    client: Option<Arc<Client>>,
    handle: &AppHandle<ShellState>,
    request: Request,
) {
    let result = (|| {
        let client = client
            .as_ref()
            .ok_or_else(|| "Server disconnected.".to_string())?;
        if let Request::Change(tag, payload) = request {
            client
                .call_result(tag, payload)?
                .ok_or("Hub update unconfirmed.")?;
        }
        let response = client
            .call_result("projectAgent.listSummaries", json!({}))?
            .ok_or("Hub list unavailable.")?;
        let rows = response["summaries"]
            .as_array()
            .ok_or("Invalid hub list.")?;
        let summaries = rows
            .iter()
            .filter_map(|row| Some((row["projectId"].as_str()?.to_owned(), row.clone())))
            .collect();
        // The roster can be unavailable when Mates is gated. Keep the last
        // known IDs in that case rather than reclassifying them as hubs.
        let mates = client.call("bots.list", json!({})).and_then(|roster| {
            Some(
                roster["bots"]
                    .as_array()?
                    .iter()
                    .filter_map(|bot| bot["id"].as_str().map(str::to_owned))
                    .collect(),
            )
        });
        Ok::<_, String>((summaries, mates))
    })();
    handle.update(move |s, tx| {
        let current = commands::shared_client();
        if !match (&client, &current) {
            (Some(sent), Some(now)) => Arc::ptr_eq(sent, now),
            (None, None) => true,
            _ => false,
        } {
            return;
        }
        s.hubs.refreshing = false;
        s.hubs.loading = false;
        s.hubs.next_refresh = tx.clock() + 3.;
        tx.wake_after(std::time::Duration::from_secs(3));
        match result {
            Ok((summaries, mates)) => {
                s.hubs.summaries = summaries;
                if let Some(mates) = mates {
                    s.hubs.mates = mates;
                }
                s.hubs.error = None;
            }
            Err(error) => s.hubs.error = Some(error),
        }
    });
}

pub(super) fn menu(s: &ShellState, id: &str, tx: &mut rune::Tx) {
    let summary = s.hubs.summary(id);
    let mut choices = Vec::new();
    if summary["archivedAt"].is_string() {
        choices.push((
            "Restore hub".to_owned(),
            "projectAgent.unarchiveGroup",
            None,
        ));
    } else {
        if summary["pausedAt"].is_string() {
            choices.push(("Resume hub".to_owned(), "projectAgent.resumeGroup", None));
        } else {
            choices.push(("Pause hub".to_owned(), "projectAgent.pauseGroup", None));
        }
        for project in s.projects.iter().filter(|p| p.kind == "project") {
            let (label, tag) = if contains(summary, "linkedProjectIds", &project.id) {
                ("Unlink", "projectAgent.unlinkProject")
            } else {
                ("Link", "projectAgent.linkProject")
            };
            choices.push((
                format!("{label} {}", project.name),
                tag,
                Some(project.id.clone()),
            ));
        }
        choices.push(("Archive hub".to_owned(), "projectAgent.archiveGroup", None));
    }
    let mut menu = PopupMenu::new();
    let mut repositories = Vec::new();
    for (i, (label, _, linked)) in choices.iter().enumerate() {
        let item = PopupItem::new(i.to_string(), label.clone());
        if linked.is_some() {
            repositories.push(item);
        } else {
            menu = menu.item(item);
        }
    }
    if repositories.len() == 1 {
        menu = menu.items(repositories);
    } else if !repositories.is_empty() {
        menu = menu.submenu("Projects", PopupMenu::new().items(repositories));
    }
    let project = id.to_owned();
    tx.popup_menu(
        menu,
        format!("hub-actions-{id}"),
        move |s: &mut ShellState, result, _| {
            let Some((_, tag, linked)) = result
                .and_then(|v| v.parse::<usize>().ok())
                .and_then(|i| choices.get(i))
            else {
                return;
            };
            s.hubs.restore = false;
            let mut payload =
                json!({"projectId":project,"requestId":uuid::Uuid::new_v4().to_string()});
            if let Some(repo) = linked {
                payload["linkedProjectId"] = json!(repo);
            }
            s.hubs.loading = true;
            s.hubs.refreshing = true;
            commands::send(ShellCommand::Hubs(Request::Change(tag, payload)));
        },
    );
}
