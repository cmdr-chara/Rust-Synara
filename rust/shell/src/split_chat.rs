//! A split can be divided once more, perpendicular to its parent.
use crate::{
    col, commands, el, preferences, row, state::MessageRow, text, type_, El, Kit, ShellState,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Serialize, Deserialize)]
pub(crate) struct Layout {
    sides: [Vec<Option<String>>; 2],
    horizontal: bool,
    ratios: [f32; 3],
}

impl Layout {
    fn new(id: String) -> Self {
        Self {
            sides: [vec![Some(id)], vec![None]],
            horizontal: true,
            ratios: [0.5; 3],
        }
    }

    pub(super) fn threads(&self) -> impl Iterator<Item = &String> {
        self.sides.iter().flatten().flatten()
    }

    fn valid(&self) -> bool {
        let mut ids = std::collections::HashSet::new();
        self.sides.iter().all(|side| (1..=2).contains(&side.len()))
            && self.ratios.iter().all(|r| (0.25..=0.75).contains(r))
            && self.threads().all(|id| !id.is_empty() && ids.insert(id))
            && !ids.is_empty()
    }

    fn remove(&mut self, side: usize, slot: usize) -> bool {
        self.sides[side].remove(slot);
        if self.sides[side].is_empty() {
            if self.sides[1 - side].len() == 1 {
                return false;
            }
            let [a, b] = std::mem::take(&mut self.sides[1 - side])
                .try_into()
                .unwrap();
            self.sides = [vec![a], vec![b]];
            self.horizontal = !self.horizontal;
            self.ratios = [self.ratios[2 - side], 0.5, 0.5];
        }
        self.threads().next().is_some()
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) layout: Option<Layout>,
    pub(crate) history: HashMap<String, Vec<MessageRow>>,
    pub(super) drafts: HashMap<Option<String>, (rune::TextEdit, Vec<String>)>,
    draft_modes: Option<(String, String)>,
    pub(super) starting: HashMap<ComposerTarget, std::sync::Weak<std::sync::OnceLock<String>>>,
    pub(super) pending_modes: HashMap<String, usize>,
    search: [rune::TextEdit; 4],
}

#[derive(PartialEq, Eq, Hash)]
pub(super) enum ComposerTarget {
    Thread(String),
    Project(String),
}

pub(super) fn contains(s: &ShellState, id: &str) -> bool {
    s.split_chat
        .layout
        .as_ref()
        .is_some_and(|layout| layout.threads().any(|t| t == id))
}

pub(super) fn active(s: &ShellState) -> Option<&Layout> {
    let id = s.selected_thread.as_deref()?;
    s.split_chat
        .layout
        .as_ref()
        .filter(|l| l.valid() && l.threads().any(|t| t == id))
}

pub(super) fn start(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    let Some(id) = s.selected_thread.clone() else {
        return false;
    };
    if s.surface != "chat" || active(s).is_some() {
        return false;
    }
    s.split_chat.layout = Some(Layout::new(id));
    s.split_chat.search = Default::default();
    s.split_chat.history.clear();
    preferences::save_navigation(s);
    tx.focus("split-search-2", false);
    true
}

pub(super) fn restore(s: &mut ShellState) {
    let Some(layout) = s.split_chat.layout.as_mut() else {
        return;
    };
    if !layout.valid() {
        s.split_chat.layout = None;
        return;
    }
    for slot in layout.sides.iter_mut().flatten() {
        if let Some(id) = slot {
            if !s
                .threads
                .iter()
                .any(|t| &t.id == id && crate::workspace_sidebar::thread_sidebar_visible(t))
            {
                *slot = None;
            }
        }
    }
}

pub(super) fn switch_thread(s: &mut ShellState, next: Option<&String>) {
    if s.selected_thread.as_ref() == next {
        return;
    }
    s.voice = None;
    crate::automations::setup::Setup::cancel(s);
    if let Some(current) = s.selected_thread.as_ref() {
        if contains(s, current) && !s.messages.is_empty() {
            s.split_chat.history.insert(current.clone(), std::mem::take(&mut s.messages));
        }
    } else {
        s.split_chat.draft_modes = Some((s.runtime_mode.clone(), s.interaction_mode.clone()));
    }
    let prompt = std::mem::take(&mut s.prompt);
    let attachments = std::mem::take(&mut s.attachments);
    if !prompt.text.is_empty() || !attachments.is_empty() {
        s.split_chat.drafts.insert(s.selected_thread.clone(), (prompt, attachments));
    }
    if let Some((prompt, attachments)) = s.split_chat.drafts.remove(&next.cloned()) {
        s.prompt = prompt;
        s.attachments = attachments;
    }
    s.working = false;
    s.runtime_menu_open = false;
    s.extras_menu_open = false;
    if next.is_none() {
        (s.runtime_mode, s.interaction_mode) = s.split_chat.draft_modes.take()
            .unwrap_or_else(|| ("full-access".into(), "default".into()));
    } else {
        s.interaction_mode = "default".into();
        s.runtime_mode = "approval-required".into();
    }
}

fn choose(s: &mut ShellState, index: usize, id: String, tx: &mut rune::Tx) {
    if !contains(s, &id) {
        let Some(layout) = s.split_chat.layout.as_mut() else {
            return;
        };
        let Some(slot) = layout.sides[index / 2].get_mut(index % 2) else {
            return;
        };
        *slot = Some(id.clone());
        s.split_chat.search[index] = Default::default();
    }
    if s.selected_thread.as_ref() != Some(&id) {
        commands::open_thread(s, id, tx);
    }
    tx.focus("prompt", false);
}

fn close(s: &mut ShellState, index: usize, tx: &mut rune::Tx) {
    let Some(layout) = s.split_chat.layout.as_mut() else {
        return;
    };
    let keep = layout.remove(index / 2, index % 2);
    let next = layout.threads().next().cloned();
    if let Some(next) = next {
        if s.selected_thread
            .as_deref()
            .is_none_or(|id| !contains(s, id))
        {
            commands::open_thread(s, next, tx);
        }
    }
    if !keep {
        s.split_chat.layout = None;
        s.split_chat.history.clear();
    }
    s.split_chat.search = Default::default();
    commands::sync_thread_streams(s);
    preferences::save_navigation(s);
}

fn choices<'a>(
    s: &'a ShellState,
    index: usize,
) -> impl Iterator<Item = (&'a crate::state::ThreadRow, &'a str)> {
    let query = s.split_chat.search[index].text.trim().to_lowercase();
    s.threads
        .iter()
        .filter(|t| crate::workspace_sidebar::thread_sidebar_visible(t) && s.thread_in_space(t))
        .filter_map(move |t| {
            let project = s
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map_or("Project", |p| p.name.as_str());
            (query.is_empty()
                || t.title.to_lowercase().contains(&query)
                || project.to_lowercase().contains(&query))
            .then_some((t, project))
        })
}

fn picker(s: &ShellState, k: &Kit, index: usize) -> El {
    let input = rune::text_input(&s.split_chat.search[index], type_::body())
        .key(format!("split-search-{index}"))
        .label("Select a chat")
        .single_line()
        .h(34.)
        .w_full()
        .px(10.)
        .radius(8.)
        .border(1., k.c.border_base)
        .placeholder("Select a chat", k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .on_edit(move |s: &mut ShellState| &mut s.split_chat.search[index])
        .on_input_key(move |s: &mut ShellState, ev, tx| match ev.key {
            rune::Key::Escape => {
                close(s, index, tx);
                true
            }
            rune::Key::Enter => {
                let next = choices(s, index)
                    .find(|(t, _)| !contains(s, &t.id))
                    .map(|(t, _)| t.id.clone());
                if let Some(id) = next {
                    choose(s, index, id, tx)
                }
                true
            }
            _ => false,
        });
    let mut list = col()
        .key(format!("split-choices-{index}"))
        .min_h(0.)
        .w_full()
        .gap(2.)
        .scroll(rune::ScrollSpec::default());
    let mut any = false;
    for (thread, project) in choices(s, index) {
        any = true;
        let id = thread.id.clone();
        let taken = contains(s, &id);
        let mut item = row()
            .key(format!("split-choice-{index}-{id}"))
            .items_center()
            .w_full()
            .px(8.)
            .h(32.)
            .radius(6.)
            .gap(8.)
            .child(
                text(thread.title.clone())
                    .font(type_::body())
                    .color(if taken { k.c.text_faint } else { k.c.text_base })
                    .grow(1.)
                    .min_w(0.)
                    .truncate(),
            )
            .child(
                text(project.to_owned())
                    .font(type_::ui_xs())
                    .color(k.c.text_muted)
                    .max_w(128.)
                    .truncate(),
            );
        if !taken {
            item = crate::motion::interactive_button(
                item.role("button")
                    .label(format!("Select chat {}", thread.title)),
                k.c.layer_02,
            )
            .on_press_tx(move |s: &mut ShellState, tx| choose(s, index, id.clone(), tx));
        }
        list = list.child(item);
    }
    if !any {
        list = list.child(text("No results").font(type_::body()).color(k.c.text_muted));
    }
    col()
        .key(format!("split-picker-{index}"))
        .grow(1.)
        .min_h(0.)
        .items_center()
        .px(24.)
        .pt(30.)
        .child(
            col()
                .w_full()
                .max_w(384.)
                .min_h(0.)
                .gap(8.)
                .child(input)
                .child(list),
        )
        .into()
}

fn pane(s: &ShellState, k: &Kit, index: usize, id: Option<&String>, main: &mut Option<El>) -> El {
    let selected = id.is_some() && id == s.selected_thread.as_ref();
    let title = id
        .and_then(|tid| s.threads.iter().find(|t| &t.id == tid))
        .map_or("Empty pane", |t| t.title.as_str());
    let mut header = row()
        .key(format!("split-header-{index}"))
        .w_full()
        .h(34.)
        .px(8.)
        .items_center()
        .gap(4.);
    if let Some(id) = id {
        let target = id.clone();
        header = header.child(
            el().key(format!("split-title-{index}"))
                .role("button")
                .label(format!(
                    "{} {title}",
                    if selected {
                        "Active pane:"
                    } else {
                        "Focus pane:"
                    }
                ))
                .grow(1.)
                .min_w(0.)
                .child(
                    text(title.to_owned())
                        .font(type_::body())
                        .color(if selected {
                            k.c.text_base
                        } else {
                            k.c.text_muted
                        })
                        .truncate(),
                )
                .on_press_tx(move |s: &mut ShellState, tx| choose(s, index, target.clone(), tx)),
        );
    } else {
        header = header.child(el().grow(1.));
    }
    let button = |name: &str, label: String| {
        crate::motion::interactive_button(
            el().key(format!("split-{name}-{index}"))
                .role("button")
                .label(label)
                .size(24., 24.)
                .radius(6.)
                .center(),
            k.c.layer_02,
        )
    };
    let layout = s.split_chat.layout.as_ref().unwrap();
    if id.is_some() && layout.sides[index / 2].len() == 1 {
        let direction = if layout.horizontal { "below" } else { "right" };
        header = header.child(
            button("add", format!("Split {title} {direction}"))
                .child(
                    text(if layout.horizontal { "⊟" } else { "◫" })
                        .font(type_::body())
                        .color(k.c.text_muted),
                )
                .on_press_tx(move |s: &mut ShellState, tx| {
                    if let Some(layout) = s
                        .split_chat
                        .layout
                        .as_mut()
                        .filter(|l| l.sides[index / 2].len() == 1)
                    {
                        layout.sides[index / 2].push(None);
                        layout.ratios[1 + index / 2] = 0.5;
                        preferences::save_navigation(s);
                        tx.focus(format!("split-search-{}", index + 1), false);
                    }
                }),
        );
    }
    header = header.child(
        button("close", format!("Close pane: {title}"))
            .child(text("×").font(type_::body()).color(k.c.text_muted))
            .on_press_tx(move |s: &mut ShellState, tx| close(s, index, tx)),
    );
    let body = if selected {
        main.take().unwrap()
    } else if let Some(id) = id {
        let target = id.clone();
        let mut list = col()
            .key(format!("split-history-{id}"))
            .w_full()
            .gap(14.)
            .px(12.)
            .py(10.);
        if let Some(messages) = s.split_chat.history.get(id) {
            for (i, m) in messages.iter().enumerate() {
                list = list.child(crate::workspace_dock::compact_message(
                    s,
                    k,
                    m,
                    format!("split-{id}-{i}"),
                ));
            }
        }
        el().key(format!("split-scroll-{id}"))
            .grow(1.)
            .min_h(0.)
            .scroll(rune::ScrollSpec::stick_bottom())
            .child(list)
            .on_press_tx(move |s: &mut ShellState, tx| choose(s, index, target.clone(), tx))
            .into()
    } else {
        picker(s, k, index)
    };
    col()
        .key(format!("split-pane-{index}"))
        .min_w(0.)
        .min_h(0.)
        .grow(1.)
        .clip_rounded(0.)
        .child(header)
        .child(body)
        .into()
}

fn pair(
    k: &Kit,
    horizontal: bool,
    node: usize,
    ratio: f32,
    extent: f32,
    first: El,
    second: El,
) -> El {
    let extent = (extent - 7.).max(1.);
    let group = if horizontal { row() } else { col() };
    let wrapper = col()
        .key(format!("split-first-{node}"))
        .min_w(0.)
        .min_h(0.)
        .child(first);
    let wrapper = if horizontal {
        wrapper.w(extent * ratio).h_full()
    } else {
        wrapper.h(extent * ratio).w_full()
    };
    let bar = el().key(format!("split-divider-{node}")).center();
    let bar = if horizontal {
        bar.w(7.)
            .h_full()
            .child(el().w(1.).h_full().fill(k.c.border_base))
    } else {
        bar.h(7.)
            .w_full()
            .child(el().h(1.).w_full().fill(k.c.border_base))
    };
    group
        .key(format!("split-group-{node}"))
        .grow(1.)
        .min_w(0.)
        .min_h(0.)
        .child(wrapper)
        .child(
            bar.on_drag(move |s: &mut ShellState, drag: &mut rune::Drag, _tx| {
                let Some(layout) = s.split_chat.layout.as_mut() else {
                    return;
                };
                if drag.phase == rune::Phase::Down {
                    drag.data = layout.ratios[node];
                }
                let delta = if horizontal { drag.dx } else { drag.dy };
                layout.ratios[node] = (drag.data + delta / extent).clamp(0.25, 0.75);
                if drag.phase == rune::Phase::Up {
                    preferences::save_navigation(s);
                }
            }),
        )
        .child(second)
        .into()
}

pub(super) fn active_width(s: &ShellState, width: f32) -> f32 {
    let Some(layout) = active(s) else {
        return width;
    };
    for (i, side) in layout.sides.iter().enumerate() {
        if let Some(j) = side.iter().position(|id| id == &s.selected_thread) {
            let (node, pos) = if layout.horizontal {
                (0, i)
            } else if side.len() == 2 {
                (i + 1, j)
            } else {
                return width;
            };
            let ratio = layout.ratios[node];
            return (width - 7.).max(0.) * if pos == 0 { ratio } else { 1. - ratio };
        }
    }
    width
}

pub(super) fn render(s: &ShellState, k: &Kit, main: El, width: f32, height: f32) -> El {
    let Some(layout) = active(s) else { return main };
    let mut main = Some(main);
    let height = (height - 46.).max(0.);
    let mut side = |i: usize| {
        let children = &layout.sides[i];
        let first = pane(s, k, i * 2, children[0].as_ref(), &mut main);
        if children.len() == 1 {
            return first;
        }
        let second = pane(s, k, i * 2 + 1, children[1].as_ref(), &mut main);
        pair(
            k,
            !layout.horizontal,
            i + 1,
            layout.ratios[i + 1],
            if layout.horizontal { height } else { width },
            first,
            second,
        )
    };
    pair(
        k,
        layout.horizontal,
        0,
        layout.ratios[0],
        if layout.horizontal { width } else { height },
        side(0),
        side(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn collapse_promotes_the_other_split_and_preserves_its_ratio() {
        let mut l = Layout::new("a".into());
        l.sides[1] = vec![Some("b".into()), Some("c".into())];
        l.ratios[2] = 0.65;
        assert!(l.remove(0, 0));
        assert!(!l.horizontal);
        assert_eq!(l.ratios[0], 0.65);
        assert_eq!(l.threads().collect::<Vec<_>>(), ["b", "c"]);
        assert!(!l.remove(1, 0));
    }

    #[test]
    fn reject_duplicate_threads_and_out_of_range_saved_ratios() {
        let mut l = Layout::new("a".into());
        assert!(l.valid());
        l.sides[1][0] = Some("a".into());
        assert!(!l.valid());
        l.sides[1][0] = None;
        l.ratios[0] = 0.76;
        assert!(!l.valid());
    }
}
