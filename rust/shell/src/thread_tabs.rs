use crate::commands::open_thread;
use crate::state::ThreadRow;
use crate::{el, row, text, type_, Color, El, Kit, ShellState};

struct DragTab(String);

pub(super) fn record(s: &mut ShellState, id: &str, tx: &mut rune::Tx) {
    #[cfg(target_os = "macos")]
    {
        s.island.dirty = true;
        s.appsnap.interact(Some(id.to_owned()));
    }
    s.thread_visits
        .insert(id.to_owned(), chrono::Utc::now().timestamp_millis());
    if let Some(project) = s.threads.iter().find(|t| t.id == id).and_then(|t| {
        s.projects
            .iter()
            .find(|p| p.id == t.project_id && p.kind == "project")
    }) {
        let key = project.space_id.clone().unwrap_or_default();
        s.space_threads.insert(key.clone(), id.to_owned());
        s.space_projects.insert(key, project.id.clone());
        if project.space_id != s.active_space_id {
            s.active_space_id = project.space_id.clone();
            s.sidebar_search_input = Default::default();
        }
    }
    if !s.thread_tabs.iter().any(|tab| tab == id) {
        s.thread_tabs.push(id.to_owned());
    }
    crate::preferences::save_navigation(s);
    tx.scroll_into_view_in("open-thread-tabs", format!("thread-tab-{id}"));
}

pub(super) fn restore(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    if !s.restore_navigation || !s.threads_hydrated {
        return false;
    }
    s.restore_navigation = false;
    if s.surface != "chat"
        || s.selected_thread.is_some()
        || s.draft_project_id.is_some()
        || !s.prompt.text.is_empty()
    {
        return false;
    }
    let key = s.active_space_id.as_deref().unwrap_or_default();
    if let Some(thread) = s.threads.iter().find(|t| {
        Some(&t.id) == s.space_threads.get(key)
            && s.thread_tabs.contains(&t.id)
            && s.thread_in_space(t)
            && t.snoozed_until.is_none()
            && crate::workspace_sidebar::thread_sidebar_visible(t)
    }) {
        open_thread(s, thread.id.clone(), tx);
        crate::split_chat::restore(s);
        return true;
    }
    s.draft_project_id = s
        .space_projects
        .get(key)
        .filter(|id| {
            s.projects
                .iter()
                .any(|p| &p.id == *id && s.project_in_space(p))
        })
        .cloned();
    s.draft_project_id.is_some()
}

fn tabs(s: &ShellState) -> Vec<&ThreadRow> {
    let selected = s
        .selected_thread
        .as_ref()
        .filter(|id| !s.thread_tabs.contains(id));
    s.thread_tabs
        .iter()
        .chain(selected)
        .filter_map(|id| s.threads.iter().find(|t| &t.id == id))
        .filter(|thread| crate::workspace_sidebar::thread_sidebar_visible(thread))
        .collect()
}

fn move_tab(s: &mut ShellState, source: &str, target: &str) {
    let index = |id: &str| s.thread_tabs.iter().position(|t| t == id);
    if let (Some(from), Some(to)) = (index(source), index(target)) {
        if from != to {
            let id = s.thread_tabs.remove(from);
            s.thread_tabs.insert(to, id);
            crate::preferences::save_navigation(s);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Close {
    Single,
    Left,
    Right,
    Others,
}

pub(super) fn close(s: &mut ShellState, id: &str, scope: Close, tx: &mut rune::Tx) {
    let visible = tabs(s);
    let Some(index) = visible.iter().position(|t| t.id == id) else {
        return;
    };
    let mut closed = std::collections::HashSet::new();
    for (i, thread) in visible.iter().enumerate() {
        if match scope {
            Close::Single => i == index,
            Close::Left => i < index,
            Close::Right => i > index,
            Close::Others => i != index,
        } {
            closed.insert(thread.id.clone());
        }
    }
    let next = if matches!(scope, Close::Single) {
        visible
            .get(index + 1)
            .or_else(|| index.checked_sub(1).map(|i| &visible[i]))
            .map(|t| t.id.clone())
    } else {
        Some(id.to_owned())
    };
    s.thread_tabs.retain(|tab| !closed.contains(tab));
    s.space_threads.retain(|_, id| !closed.contains(id));
    if s.selected_thread
        .as_ref()
        .is_some_and(|current| closed.contains(current))
    {
        let project = s
            .threads
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.project_id.clone());
        crate::open_new_chat_landing(s);
        s.draft_project_id = project;
        if let Some(next) = next {
            open_thread(s, next, tx);
        }
    }
    crate::preferences::save_navigation(s);
}

pub(super) fn command(s: &mut ShellState, command: &str, tx: &mut rune::Tx) -> bool {
    if s.surface != "chat" {
        return false;
    }
    if command == "threadTab.close" {
        let Some(id) = s.selected_thread.clone() else {
            return false;
        };
        close(s, &id, Close::Single, tx);
        return true;
    }
    let visible = tabs(s);
    if visible.is_empty() {
        return false;
    }
    let active = visible
        .iter()
        .position(|t| Some(&t.id) == s.selected_thread.as_ref());
    let len = visible.len();
    let index = match command {
        "threadTab.next" => active.map_or(0, |i| (i + 1) % len),
        "threadTab.previous" => (active.unwrap_or(0) + len - 1) % len,
        _ => {
            let Some(number) = command
                .strip_prefix("threadTab.jump.")
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..=len.min(9)).contains(n))
            else {
                return false;
            };
            number - 1
        }
    };
    if Some(index) != active {
        open_thread(s, visible[index].id.clone(), tx);
    }
    true
}

pub(super) fn strip(s: &ShellState, k: &Kit) -> Option<El> {
    let threads = tabs(s);
    if threads.is_empty() {
        return None;
    }
    let em = f32::from(s.chat_font_size_px);
    let mut list = row().key("thread-tab-list").items_center().gap(2.);
    for thread in threads {
        let id = &thread.id;
        let active = Some(id) == s.selected_thread.as_ref();
        let open = id.clone();
        let close_id = id.clone();
        let rename = id.clone();
        let title = thread.title.clone();
        let target = id.clone();
        let context = id.clone();
        let terminal = s
            .terminal_workspaces
            .get(id)
            .is_some_and(|ws| ws.entry_point == "terminal");
        let icon = if terminal {
            &rune_theme_opencode::icons::TERMINAL
        } else {
            crate::provider_glyph(&thread.provider)
        };
        list = list.child(
            row()
                .key(format!("thread-tab-{id}"))
                .role("button")
                .label(if active {
                    format!("Active tab: {}", thread.title)
                } else {
                    format!("Open tab: {}", thread.title)
                })
                .h(26.)
                .w(18. * em)
                .min_w(12. * em)
                .shrink()
                .px(8.)
                .gap(6.)
                .items_center()
                .radius(7.)
                .fill(if active {
                    k.c.layer_01
                } else {
                    Color::TRANSPARENT
                })
                .border(if active { 0.5 } else { 0. }, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .child(rune::icon(icon, 14.).color(k.c.text_muted))
                .child(
                    el().key(format!("tab-title-{id}"))
                        .grow(1.)
                        .min_w(0.)
                        .child(
                            text(thread.title.clone())
                                .font(type_::body())
                                .color(k.c.text_base)
                                .truncate(),
                        ),
                )
                .child(
                    el().key(format!("tab-close-{id}"))
                        .role("button")
                        .label(format!("Close {}", thread.title))
                        .size(14., 14.)
                        .center()
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CLOSE, 9.)
                                .color(k.c.text_muted),
                        )
                        .on_press_tx(move |s: &mut ShellState, tx| {
                            close(s, &close_id, Close::Single, tx)
                        }),
                )
                .on_press_tx(move |s: &mut ShellState, tx| {
                    if s.selected_thread.as_ref() != Some(&open) {
                        open_thread(s, open.clone(), tx);
                    }
                })
                .on_double_press_tx(move |s: &mut ShellState, tx| {
                    s.rename_input = rune::TextEdit::new(&title);
                    s.rename_thread = Some(rename.clone());
                    tx.focus("rename-input", true);
                })
                .pointer_buttons([rune::PointerButton::Secondary])
                .on_secondary_press(move |s: &mut ShellState, point, _| {
                    s.thread_menu = Some((context.clone(), point.x, point.y));
                    s.thread_menu_delete_confirm = None;
                })
                .drag_payload(DragTab(id.clone()))
                .on_payload_drop_as(move |s: &mut ShellState, from: &DragTab, _, _| {
                    move_tab(s, &from.0, &target)
                }),
        );
    }
    Some(
        el().key("open-thread-tabs")
            .min_w(0.)
            .shrink()
            .scroll_x()
            .scroll_edge_fade(12.)
            .child(list),
    )
}
