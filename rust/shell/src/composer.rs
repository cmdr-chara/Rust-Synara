//! The composer, structured 1:1 with upstream Electron: a centered 736px
//! column, the surface card (radius 19.2, card fill, hairline border), the
//! editor area, and the footer row with the model chip capsule on the left
//! and the round send button on the right.

use crate::state::ShellState;
use crate::theme::Synara;
use rune::tok::type_;
use rune::{Color, El, col, el, row, text, text_input};
use rune_theme_opencode::icons::{ARROW_UP, CHEVRON_DOWN};

pub const CHAT_COLUMN_MAX: f32 = 736.0;

/// Upstream chips show the short model name, not the full provider/model slug.
pub fn display_name(name_or_slug: &str) -> String {
    let short = name_or_slug.rsplit('/').next().unwrap_or(name_or_slug);
    short.to_string()
}
const COMPOSER_RADIUS: f32 = 19.2;
const CAPSULE_H: f32 = 28.0;

pub const EFFORTS: [&str; 5] = ["Minimal", "Low", "Medium", "High", "Max"];

fn effort_bars(t: &Synara, effort: usize) -> El {
    let mut bars = row().key("effort-bars").gap(1.0).items_end().h(12.0);
    for i in 0..4 {
        let h = 3.0 + 2.0 * i as f32;
        let filled = i < effort;
        bars = bars.child(
            el().key(format!("bar-{i}"))
                .size(3.0, h)
                .radius(1.0)
                .fill(if filled { t.accent_blue } else { t.border }),
        );
    }
    bars
}

fn model_chip(s: &ShellState, t: &Synara) -> El {
    row().key("model-chip")
        .role("button")
        .label("Model picker")
        .h(CAPSULE_H)
        .px(6.0)
        .gap(6.0)
        .items_center()
        .child(if s.model_explicit {
            el().key("model-chip-name-explicit").into()
        } else {
            el().key("model-chip-adaptive-icon")
                .center()
                .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 13.0).color(t.foreground))
                .into()
        })
        .child(
            text(if s.model_explicit { display_name(&s.model_name) } else { "Adaptive".to_string() })
                .font(type_::LABEL)
                .color(t.foreground),
        )
        .child(if s.model_explicit {
            row().key("model-chip-effort")
                .gap(6.0)
                .items_center()
                .child(
                    text(EFFORTS[s.effort])
                        .font(type_::LABEL)
                        .color(t.muted_foreground),
                )
                .child(effort_bars(t, s.effort))
                .into()
        } else {
            el().key("model-chip-effort-none").into()
        })
        .on_press(|s: &mut ShellState| {
            s.picker_open = !s.picker_open;
            if s.picker_open {
                if let Some(m) = s.models.iter().find(|m| m.slug == s.model_slug) {
                    s.picker_tab = m.provider.clone();
                }
            }
        })
}

fn send_button(s: &ShellState, t: &Synara) -> El {
    let has_text = !s.prompt.text.trim().is_empty();
    el().key("send-button")
        .role("button")
        .label("Send message")
        .size(28.0, 28.0)
        .radius(9999.0)
        .center()
        .fill(if has_text {
            t.foreground
        } else {
            // measured upstream disabled prominent circle ≈ #cdcdcd light / #4a4a4a dark
            crate::theme::c(if s.dark_theme { "#4a4a4a" } else { "#cdcdcd" })
        })
        .child(
            rune::icon(&ARROW_UP, 14.0).color(if has_text { t.background } else { crate::theme::c("#ffffff") }),
        )
        .on_press(|s: &mut ShellState| {
            let text = s.prompt.text.clone();
            if !text.trim().is_empty() {
                s.prompt = rune::TextEdit::new("");
                crate::commands::send(crate::commands::ShellCommand::SendMessage(text));
            }
        })
}

/// upstream context meter: a small ring beside the model chip showing context
/// window usage; empty state is a plain ring outline.
fn context_meter(t: &Synara) -> El {
    el().key("context-meter")
        .role("button")
        .label("Context usage")
        .size(13.0, 13.0)
        .radius(9999.0)
        .border(1.5, t.muted_foreground)
}

fn plus_button(t: &Synara) -> El {
    el().key("composer-plus")
        .role("button")
        .label("Add attachment")
        .size(28.0, 28.0)
        .radius(9999.0)
        .center()
        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 13.0).color(t.muted_foreground))
        .on_press(|s: &mut ShellState| {
            s.extras_menu_open = !s.extras_menu_open;
        })
}

fn input_editor(s: &ShellState, t: &Synara, placeholder: &str) -> El {
    text_input(&s.prompt, type_::BODY)
        .key("prompt")
        .grow(1.0)
        .placeholder(placeholder, t.muted_foreground)
        .on_edit(|s: &mut ShellState| &mut s.prompt)
        .on_submit(|s: &mut ShellState, _tx| {
            let text = s.prompt.text.clone();
            if !text.trim().is_empty() {
                s.prompt = rune::TextEdit::new("");
                crate::commands::send(crate::commands::ShellCommand::SendMessage(text));
            }
        })
        .into()
}

fn footer_strip(s: &ShellState, t: &Synara) -> El {
    // upstream started-thread strip BELOW the pill: runtime mode left, model chip right
    row().key("composer-strip")
        .w_full()
        .px(8.0)
        .pt(4.0)
        .items_center()
        .child(
            row().key("runtime-mode-chip")
                .role("button")
                .label("Runtime mode")
                .gap(4.0)
                .items_center()
                .child(rune::icon(&rune_kit::glyphs::WARNING, 11.0).color(t.muted_foreground))
                .child(text("Full access".to_string()).font(type_::LABEL).color(t.muted_foreground))
                .child(rune::icon(&CHEVRON_DOWN, 10.0).color(t.muted_foreground)),
        )
        .child(el().key("strip-spacer").grow(1.0))
        .child(model_chip(s, t))
}

fn pill_composer(s: &ShellState, t: &Synara) -> El {
    // upstream in-thread composer: ONE card contains both the input pill row and
    // the strip below (runtime mode accent left, model chip right).
    let pill = row().key("composer-pill")
        .w_full()
        .h(40.0)
        .pl(8.0)
        .pr(6.0)
        .gap(6.0)
        .items_center()
        .fill(t.chip_fill)
        .radius(9999.0)
        .child(plus_button(t))
        .child(input_editor(s, t, "Do anything in Synara").grow(1.0))
        .child(send_button(s, t));
    let strip = row().key("composer-strip")
        .w_full()
        .px(10.0)
        .py(6.0)
        .items_center()
        .child(
            row().key("runtime-mode-chip")
                .role("button")
                .label("Runtime mode")
                .gap(4.0)
                .items_center()
                .child(rune::icon(&rune_kit::glyphs::WARNING, 11.0).color(t.accent_orange))
                .child(text(if s.runtime_mode == "approval-required" { "Approval required".to_string() } else { "Full access".to_string() }).font(type_::LABEL).color(t.accent_orange))
                .child(rune::icon(&CHEVRON_DOWN, 10.0).color(t.accent_orange))
                .on_press(|s: &mut ShellState| {
                    s.runtime_menu_open = !s.runtime_menu_open;
                }),
        )
        .child(el().key("strip-spacer").grow(1.0))
        .child(
            row().key("strip-right").gap(8.0).items_center()
                .child(model_chip(s, t))
                .child(context_meter(t)),
        );
    col().key("composer-column")
        .w_full()
        .child(
            col().key("composer-surface")
                .w_full()
                .fill(t.card)
                .border(1.0, t.border)
                .radius(COMPOSER_RADIUS)
                .child(row().key("pill-row").px(8.0).pt(8.0).child(pill))
                .child(strip),
        )
}

fn block_composer(s: &ShellState, t: &Synara) -> El {
    // upstream home/empty-state composer: three rows inside the card —
    // project/branch + workspace row, editor row with change-model hint,
    // footer row with + / full-access / model chip / send.
    let project_name = s.projects.first().map(|p| p.name.clone()).unwrap_or_default();
    let header = row().key("composer-header")
        .px(12.0)
        .pt(10.0)
        .pb(4.0)
        .gap(14.0)
        .items_center()
        .child(
            row().key("composer-project")
                .gap(6.0)
                .items_center()
                .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 12.0).color(t.muted_foreground))
                .child(
                    text(if project_name.is_empty() { "Work in a project".to_string() } else { project_name.clone() })
                        .font(type_::LABEL)
                        .color(if project_name.is_empty() { t.muted_foreground } else { t.foreground }),
                )
                .child(if project_name.is_empty() {
                    text("\u{203a}".to_string()).font(type_::LABEL).color(t.muted_foreground)
                } else {
                    text("".to_string()).font(type_::LABEL).color(t.muted_foreground)
                }),
        )
        .child(if project_name.is_empty() {
            el().key("composer-branch-none")
        } else {
            row().key("composer-branch")
                .gap(6.0)
                .items_center()
                .child(rune::icon(&rune_theme_opencode::icons::BRANCH, 12.0).color(t.muted_foreground))
                .child(text("Select branch".to_string()).font(type_::LABEL).color(t.muted_foreground))
        })
        .child(el().key("composer-header-spacer").grow(1.0))
        .child(if project_name.is_empty() {
            el().key("composer-temporary-none")
        } else {
            row().key("composer-temporary")
                .gap(6.0)
                .items_center()
                .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_WORKTREE, 12.0).color(t.muted_foreground))
                .child(text("Temporary".to_string()).font(type_::LABEL).color(t.muted_foreground))
        })
        .child(if project_name.is_empty() {
            el().key("composer-worktree-none")
        } else {
            row().key("composer-worktree")
                .gap(6.0)
                .items_center()
                .child(text("Worktree".to_string()).font(type_::LABEL).color(t.foreground))
                .child(
                    el().key("composer-worktree-check")
                        .size(12.0, 12.0)
                        .radius(3.0)
                        .border(1.0, t.border),
                )
        });

    let mut chips = row().key("composer-attachments").px(12.0).pb(2.0).gap(6.0).items_center();
    let mut has_chips = false;
    for (i, name) in s.attachments.iter().enumerate() {
        has_chips = true;
        let nm = name.clone();
        chips = chips.child(
            row().key(format!("composer-attach-{i}"))
                .px(8.0)
                .py(3.0)
                .gap(5.0)
                .items_center()
                .radius(9999.0)
                .border(1.0, t.border)
                .fill(t.chip_fill)
                .child(rune::icon(&rune_theme_opencode::icons::FILE_DOCUMENT, 10.0).color(t.muted_foreground))
                .child(text(nm.clone()).font(type_::LABEL).color(t.foreground))
                .child(
                    text("\u{00d7}".to_string())
                        .font(type_::LABEL)
                        .color(t.muted_foreground),
                )
                .on_press(move |s: &mut ShellState| {
                    if let Some(pos) = s.attachments.iter().position(|a| a == &nm) {
                        s.attachments.remove(pos);
                    }
                }),
        );
    }
    let attach_row: El = if has_chips { chips.into() } else { el().key("composer-attachments-none").into() };

    // upstream: the editor row is only the input; "Change model" is the chip's
    // accessibility label, never visible text.
    let editor = row().key("composer-editor")
        .px(14.0)
        .py(8.0)
        .items_center()
        .child(input_editor(s, t, "Do anything in Synara"));

    let footer = row().key("composer-footer")
        .px(8.0)
        .py(6.0)
        .gap(10.0)
        .items_center()
        .child(
            el().key("composer-plus")
                .role("button")
                .label("Add attachment")
                .size(24.0, 24.0)
                .center()
                .child(rune::icon(&rune_theme_opencode::icons::PLUS, 13.0).color(t.muted_foreground))
                .on_press(|s: &mut ShellState| {
                    s.extras_menu_open = !s.extras_menu_open;
                }),
        )
        .child(
            row().key("runtime-mode-chip")
                .role("button")
                .label("Runtime mode")
                .gap(5.0)
                .items_center()
                .child(rune::icon(&rune_kit::glyphs::WARNING, 11.0).color(t.accent_orange))
                .child(text(if s.runtime_mode == "approval-required" { "Approval required".to_string() } else { "Full access".to_string() }).font(type_::LABEL).color(t.accent_orange))
                .child(
                    rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 8.0).color(t.accent_orange),
                )
                .on_press(|s: &mut ShellState| {
                    s.runtime_menu_open = !s.runtime_menu_open;
                }),
        )
        .child(el().key("footer-spacer").grow(1.0))
        .child(
            row().key("footer-right").gap(8.0).items_center()
                .child(model_chip(s, t))
                .child(context_meter(t)),
        )
        .child(send_button(s, t));

    col().key("composer-column")
        .w_full()
        .child(
            col().key("composer-surface")
                .w_full()
                .fill(t.card)
                .border(1.0, t.border)
                .radius(COMPOSER_RADIUS)
                .child(header)
                .child(attach_row)
        .child(editor)
                .child(footer),
        )
}

pub fn composer(s: &ShellState, t: &Synara) -> El {
    if s.selected_thread.is_some() {
        pill_composer(s, t)
    } else {
        block_composer(s, t)
    }
}

/// Centered wrapper: the composer column sits in the middle of the main area
/// with upstream's side breathing room.
pub fn composer_wrap(s: &ShellState, t: &Synara) -> El {
    row().key("composer-wrap")
        .w_full()
        .px(24.0)
        .py(12.0)
        .center()
        .child(composer(s, t).w(CHAT_COLUMN_MAX))
}

/// Silence unused-import warnings during scaffolding.
#[allow(dead_code)]
fn _unused(t: &Synara) -> Color {
    t.input_border
}
