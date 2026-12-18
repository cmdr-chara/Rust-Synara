use super::*;
use crate::ws_client::Client;
use rune::AppHandle;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Default)]
pub(super) struct Work {
    project: Option<String>,
    epoch: u64,
    items: Vec<Value>,
    expanded: HashSet<String>,
    retry_after: f64,
}

impl Work {
    fn set_project(&mut self, next: Option<String>) {
        if self.project == next {
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.project = next;
        self.items.clear();
        self.expanded.clear();
        self.retry_after = 0.;
        commands::send(ShellCommand::WatchHub(self.project.clone(), self.epoch));
    }

    pub(super) fn disconnect(&mut self) {
        self.set_project(None);
        self.retry_after = 0.;
    }

    fn apply(&mut self, epoch: u64, event: &Value) {
        let Some(project) = self.project.as_ref().filter(|_| self.epoch == epoch) else {
            return;
        };
        match event["type"].as_str() {
            Some("snapshot") if event["overview"]["projectId"] == *project => {
                if let Some(rows) = event["overview"]["hubWorkItems"].as_array() {
                    merge(&mut self.items, rows.iter().cloned());
                }
            }
            Some("work-item-upserted") if event["projectId"] == *project => {
                merge(&mut self.items, [event["workItem"].clone()]);
            }
            _ => {}
        }
    }
}

fn merge(items: &mut Vec<Value>, incoming: impl IntoIterator<Item = Value>) {
    let mut positions: HashMap<String, usize> = items
        .iter()
        .enumerate()
        .filter_map(|(i, row)| Some((row["id"].as_str()?.to_owned(), i)))
        .collect();
    for item in incoming {
        let (Some(id), Some(revision)) = (item["id"].as_str(), item["revision"].as_u64()) else {
            continue;
        };
        if let Some(&index) = positions.get(id) {
            if revision > items[index]["revision"].as_u64().unwrap_or_default() {
                items[index] = item;
            }
        } else {
            positions.insert(id.to_owned(), items.len());
            items.push(item);
        }
    }
}

// The sidebar needs the compact list for every hub. Only an open
// coordinator transcript needs a live overview and its work items.
pub(super) fn sync(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) {
    let active = s.sidebar_mode == "hubs" && s.surface == "chat" && enabled(s);
    if !active || s.selected_thread.is_none() {
        s.hubs.work.disconnect();
        return;
    }
    if clock < s.hubs.work.retry_after {
        tx.wake_after(std::time::Duration::from_secs_f64(
            s.hubs.work.retry_after - clock,
        ));
        return;
    }
    let project = directory::projects(s)
        .find(|p| {
            let summary = s.hubs.summary(&p.id);
            summary["archivedAt"].is_null()
                && summary["coordinatorThreadId"].as_str() == s.selected_thread.as_deref()
        })
        .map(|p| p.id.clone());
    if project.is_some() && commands::shared_client().is_none() {
        return;
    }
    s.hubs.work.set_project(project);
}

pub(crate) fn watch(
    client: Option<Arc<Client>>,
    handle: &AppHandle<ShellState>,
    project: String,
    epoch: u64,
) -> Option<(Arc<Client>, String)> {
    const TAG: &str = "projectAgent.subscribe";
    let handle = handle.clone();
    let ended = handle.clone();
    let retry = move || {
        ended.update(move |s, tx| {
            if s.hubs.work.epoch == epoch {
                s.hubs.work.project = None;
                s.hubs.work.retry_after = tx.clock() + 3.;
                tx.wake_after(std::time::Duration::from_secs(3));
            }
        });
    };
    let Some((client, (id, rx))) = client.and_then(|client| {
        client
            .request(TAG, json!({"projectId":project}))
            .map(|request| (client, request))
    }) else {
        retry();
        return None;
    };
    let stream = (client.clone(), id.clone());
    std::thread::spawn(move || {
        client.read_stream(TAG, id, rx, |events| {
            let owner = client.clone();
            handle.update(move |s, _| {
                if !commands::shared_client().is_some_and(|c| Arc::ptr_eq(&c, &owner)) {
                    return;
                }
                for event in events {
                    s.hubs.work.apply(epoch, &event);
                }
            });
        });
        retry();
    });
    Some(stream)
}

pub(crate) fn cards(s: &ShellState, message: &crate::state::MessageId, k: &Kit) -> Vec<El> {
    let work = &s.hubs.work;
    let Some(thread) = s.selected_thread.as_deref() else {
        return Vec::new();
    };
    if work.project.is_none() || s.sidebar_mode != "hubs" {
        return Vec::new();
    }
    work.items
        .iter()
        .filter(|item| {
            item["sourceThreadId"] == thread
                && item["sourceMessageId"]
                    .as_str()
                    .is_some_and(|id| message.matches(id))
        })
        .map(|item| card(item, work, k))
        .collect()
}

fn card(item: &Value, work: &Work, k: &Kit) -> El {
    let id = item["id"].as_str().unwrap_or_default().to_owned();
    let title = item["title"].as_str().unwrap_or_default();
    let status = match item["state"].as_str() {
        Some("queued") => "Queued",
        Some("starting") => "Starting",
        Some("working") => "Working",
        Some("waiting") => "Waiting on you",
        Some("idle") => "Idle",
        Some("completed") => "Completed",
        Some("failed") => "Failed",
        Some("cancelled") => "Cancelled",
        _ => "",
    };
    let steps = item["progress"]["steps"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let summary = item["progress"]["summary"]
        .as_str()
        .filter(|v| !v.is_empty());
    let expanded = work.expanded.contains(&id);
    let mut header = row().w_full().items_center().gap(8.);
    if summary.is_some() || !steps.is_empty() {
        let action = if expanded { "Hide" } else { "Show" };
        let key = id.clone();
        header = header.child(
            el().key(format!("hub-progress-{id}"))
                .role("button")
                .label(format!("{action} progress for {title}"))
                .size(20., 20.)
                .center()
                .child(
                    rune::icon(
                        if expanded {
                            &rune_theme_opencode::icons::CHEVRON_DOWN
                        } else {
                            &rune_theme_opencode::icons::CHEVRON_RIGHT
                        },
                        12.,
                    )
                    .color(k.c.text_muted),
                )
                .on_press(move |s: &mut ShellState| {
                    let open = &mut s.hubs.work.expanded;
                    if !open.remove(&key) {
                        open.insert(key.clone());
                    }
                }),
        );
    }
    let mut name = el()
        .key(format!("hub-work-title-{id}"))
        .grow(1.)
        .min_w(0.)
        .child(
            text(title)
                .font(type_::label_medium())
                .color(k.c.text_base)
                .truncate(),
        );
    if let Some(worker) = item["workerThreadId"].as_str().filter(|id| !id.is_empty()) {
        let worker = worker.to_owned();
        name = name.role("button").label(title.to_owned()).on_press_tx(
            move |s: &mut ShellState, tx| commands::open_thread(s, worker.clone(), tx),
        );
    }
    let mut card = col()
        .key(format!("hub-work-{id}"))
        .label(format!("Work: {title}"))
        .w_full()
        .border(1., k.c.border_base)
        .radius(12.)
        .px(12.)
        .py(8.)
        .gap(4.)
        .child(
            header
                .child(name)
                .child(text(status).font(type_::ui_sm()).color(k.c.text_muted)),
        );
    let detail = |line: &str| {
        text(line.to_owned())
            .w_full()
            .wrap()
            .font(type_::ui_sm())
            .color(k.c.text_muted)
    };
    if item["state"] == "queued" {
        card = card.children(item["queueReason"].as_str().map(detail));
    }
    if expanded {
        card = card.children(summary.map(detail));
        for step in steps {
            let marker = match step["status"].as_str() {
                Some("completed") => "✓",
                Some("inProgress") => "●",
                _ => "○",
            };
            if let Some(line) = step["text"].as_str() {
                card = card.child(detail(&format!("{marker}  {line}")));
            }
        }
    }
    if let Some(result) = item["resultSummary"].as_str().filter(|s| !s.is_empty()) {
        card = card.child(
            text(result)
                .w_full()
                .wrap()
                .font(type_::ui_sm())
                .color(k.c.text_base),
        );
    }
    card.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn late_snapshots_cannot_replace_more_recent_work_or_cross_hubs() {
        let mut work = Work {
            project: Some("hub".into()),
            epoch: 2,
            ..Default::default()
        };
        let event = |project: &str, rev: u64| json!({"type":"snapshot","overview":{"projectId":project,"hubWorkItems":[{"id":"a","revision":rev},{"id":"b","revision":1}]}});
        work.apply(2, &event("hub", 1));
        work.apply(2,&json!({"type":"work-item-upserted","projectId":"hub","workItem":{"id":"a","revision":3}}));
        work.apply(2, &event("hub", 2));
        work.apply(1, &event("hub", 4));
        work.apply(2, &event("other", 5));
        assert_eq!(
            work.items,
            [
                json!({"id":"a","revision":3}),
                json!({"id":"b","revision":1})
            ]
        );
    }
}
