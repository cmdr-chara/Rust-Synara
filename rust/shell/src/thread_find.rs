use crate::{El, Kit, ShellState, col, el, row, text, type_};
use regex::{Regex, RegexBuilder};
use rune_theme_opencode::icons;

#[derive(Default)]
pub(crate) struct Search {
    input: rune::TextEdit,
    pattern: Option<Regex>,
    // One entry per occurrence, in transcript order.
    messages: Vec<usize>,
    active: usize,
}

impl Search {
    pub(crate) fn refresh(&mut self, messages: &[crate::state::MessageRow]) {
        self.messages.clear();
        if let Some(pattern) = &self.pattern {
            for (index, message) in messages.iter().enumerate() {
                self.messages
                    .extend(pattern.find_iter(&message.body).map(|_| index));
            }
        }
        self.active = self.active.min(self.messages.len().saturating_sub(1));
    }

    fn matches(&self, index: usize) -> bool {
        self.messages.get(self.active) == Some(&index)
    }
}

pub(super) fn open(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    if s.surface != "chat" || crate::terminal_workspace_terminal_tab_active(s) {
        return false;
    }
    let search = s.thread_find.get_or_insert_with(Search::default);
    search.input.set_selection(0, search.input.text.len());
    tx.focus("thread-find-input", false);
    true
}

fn close(s: &mut ShellState, tx: &mut rune::Tx) {
    s.thread_find = None;
    tx.focus("prompt", false);
}

fn navigate(s: &mut ShellState, step: isize, tx: &mut rune::Tx) {
    let Some(search) = s.thread_find.as_mut() else {
        return;
    };
    if step == 0 {
        let query = search.input.text.trim();
        search.pattern = if query.is_empty() {
            None
        } else {
            RegexBuilder::new(&regex::escape(query))
                .case_insensitive(true)
                .build()
                .ok()
        };
        search.active = 0;
    }
    search.refresh(&s.messages);
    if search.messages.is_empty() {
        return;
    }
    search.active =
        (search.active as isize + step).rem_euclid(search.messages.len() as isize) as usize;
    let i = search.messages[search.active];
    reveal(s, i, tx);
}

pub(crate) fn reveal(s: &mut ShellState, i: usize, tx: &mut rune::Tx) {
    if i >= s.messages.len() {
        return;
    }
    s.transcript_visible_limit = s.transcript_visible_limit.max(s.messages.len() - i);
    let intermediate = s.messages[i].role == "assistant"
        && s.messages[i + 1..]
            .iter()
            .take_while(|m| m.role != "user")
            .any(|m| m.role == "assistant");
    let suffix = if intermediate { "-inter" } else { "" };
    if intermediate {
        let start = s.messages[..i]
            .iter()
            .rposition(|m| m.role == "user")
            .map_or(0, |n| n + 1);
        if let Some(first) = s.messages[start..=i].iter().find(|m| m.role == "assistant") {
            s.transcript_visible_limit = s.transcript_visible_limit.max(s.messages.len() - start);
            s.expanded_turns
                .insert(format!("turn-{}", first.created_at));
        }
    }
    tx.release_stick_bottom("transcript");
    tx.scroll_into_view_in("transcript", format!("msg-{i}{suffix}"));
}

pub(super) fn active(s: &ShellState, index: usize) -> bool {
    s.thread_find
        .as_ref()
        .is_some_and(|search| search.matches(index))
}

pub(super) fn highlight(s: &ShellState, index: usize, content: El) -> El {
    let Some(search) = s.thread_find.as_ref() else {
        return content;
    };
    let Some(pattern) = &search.pattern else {
        return content;
    };
    let mut ordinal = search.messages.partition_point(|&i| i < index);
    let amber = crate::theme::c("#f5b842");
    content.highlight_texts(|body| {
        pattern
            .find_iter(body)
            .map(|hit| {
                let selected = search.matches(index) && ordinal == search.active;
                ordinal += 1;
                rune::TextHighlight::new(
                    hit.range(),
                    amber.alpha(if selected { 0.75 } else { 0.32 }),
                )
            })
            .collect::<Vec<_>>()
    })
}

pub(super) fn bar(s: &ShellState, k: &Kit) -> Option<El> {
    let search = s.thread_find.as_ref()?;
    let input = rune::text_input(&search.input, type_::body())
        .key("thread-find-input")
        .label("Find in thread")
        .single_line()
        .grow(1.)
        .min_w(0.)
        .h(44.)
        .placeholder("Search chat...", k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .on_edit(|s: &mut ShellState| &mut s.thread_find.get_or_insert_with(Search::default).input)
        .on_input_change(|s: &mut ShellState, tx| navigate(s, 0, tx))
        .on_input_key(|s: &mut ShellState, event, tx| match event.key {
            rune::Key::Escape => {
                close(s, tx);
                true
            }
            rune::Key::Enter => {
                navigate(s, if event.mods.shift { -1 } else { 1 }, tx);
                true
            }
            _ => false,
        });
    let button = |key: &str, label: &str| {
        crate::motion::interactive_button(
            el().key(format!("thread-find-{key}"))
                .role("button")
                .label(label.to_string())
                .size(24., 24.)
                .radius(12.)
                .center(),
            k.c.layer_02,
        )
    };
    let mut panel = col()
        .key("thread-find")
        .pin(None, Some(12.), Some(16.), None)
        .w(320.)
        .radius(24.)
        .fill(k.c.layer_01)
        .border(1., k.c.border_base)
        .child(
            row()
                .key("thread-find-query")
                .w_full()
                .items_center()
                .gap(10.)
                .px(16.)
                .child(rune::icon(&icons::MAGNIFYING_GLASS, 16.).color(k.c.text_muted))
                .child(input)
                .child(
                    el().key("thread-find-divider")
                        .size(1., 20.)
                        .fill(k.c.border_base),
                )
                .child(
                    button("close", "Close find (Esc)")
                        .on_press_tx(close)
                        .child(rune::icon(&icons::CLOSE, 12.).color(k.c.text_muted)),
                ),
        );
    if !search.input.text.trim().is_empty() {
        let count = search.messages.len();
        let result = if count == 0 {
            "No results".into()
        } else {
            format!("{} / {count} results", search.active + 1)
        };
        let mut controls = row()
            .key("thread-find-results")
            .w_full()
            .items_center()
            .gap(4.)
            .px(12.)
            .py(8.)
            .border_sides([0., 1., 0., 0.], k.c.border_base);
        for (id, label, arrow, step) in [
            ("prev", "Previous match (Shift+Enter)", "↑", -1),
            ("next", "Next match (Enter)", "↓", 1),
        ] {
            controls = controls.child(
                button(id, label)
                    .disabled(count == 0)
                    .on_press_tx(move |s: &mut ShellState, tx| navigate(s, step, tx))
                    .child(text(arrow).font(type_::body()).color(k.c.text_base)),
            );
        }
        panel = panel.child(
            controls
                .child(el().key("thread-find-gap").grow(1.))
                .child(text(result).font(type_::body()).color(k.c.text_muted)),
        );
    }
    Some(panel)
}
