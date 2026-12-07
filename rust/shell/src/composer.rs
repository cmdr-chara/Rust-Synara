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
    let model_label = if s.model_explicit {
        display_name(&s.model_name)
    } else {
        "Adaptive".to_string()
    };
    let label_key = if s.model_explicit {
        format!("model-label-{}", s.model_slug)
    } else {
        "model-label-adaptive".to_string()
    };
    crate::motion::interactive_button(
        row().key("model-chip")
            .role("button")
            .label("Model picker")
            .h(CAPSULE_H)
            .px(10.0)
            .gap(6.0)
            .radius(8.0)
            .border(1.0, if s.dark_theme { crate::theme::c("#ffffff10") } else { t.border })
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
                crate::motion::composer_label_enter(
                    el().key(label_key).child(
                        text(model_label)
                            .font(type_::LABEL)
                            .color(t.foreground),
                    ),
                ),
            )
            .child(if s.fast_mode {
                text("⚡".to_string())
                    .font(type_::LABEL)
                    .color(t.accent_orange)
                    .into()
            } else {
                el().key("model-chip-fast-none").w(0.0).into()
            })
            .child(if s.model_explicit {
                row().key("model-chip-effort")
                    .gap(6.0)
                    .items_center()
                    .child(
                        text(EFFORTS[s.effort.min(4)])
                            .font(type_::LABEL)
                            .color(t.muted_foreground),
                    )
                    .child(effort_bars(t, s.effort))
                    .into()
            } else {
                el().key("model-chip-effort-none").into()
            }),
        t.chip_fill,
    )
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
    if s.working {
        // upstream: while a turn runs the send circle becomes a stop control —
        // prominent fill with a small filled square glyph inside
        return el().key("send-button")
            .role("button")
            .label("Stop turn")
            .size(28.0, 28.0)
            .radius(9999.0)
            .center()
            .fill(t.foreground)
            .press_scale(0.94)
            .press_motion(crate::motion::press_in(), crate::motion::press_out())
            .child(
                el().size(9.0, 9.0).radius(1.5).fill(t.background),
            )
            .on_press(|_s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::StopTurn);
            });
    }
    el().key("send-button")
        .role("button")
        .label("Send message")
        .size(28.0, 28.0)
        .radius(9999.0)
        .center()
        .fill(if has_text {
            t.foreground
        } else {
            // measured upstream disabled prominent circle: #3a3a3a dark / #cdcdcd light
            crate::theme::c(if s.dark_theme { "#3a3a3a" } else { "#cdcdcd" })
        })
        .press_scale(0.94)
        .press_motion(crate::motion::press_in(), crate::motion::press_out())
        .child(
            rune::icon(&ARROW_UP, 14.0).color(if has_text {
                t.background
            } else {
                crate::theme::c(if s.dark_theme { "#141414" } else { "#ffffff" })
            }),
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
    crate::motion::interactive_button(
        el().key("composer-plus")
            .role("button")
            .label("Add attachment")
            .size(28.0, 28.0)
            .radius(9999.0)
            .center()
            .fill(t.button_secondary_hover)
            .child(rune::icon(&rune_theme_opencode::icons::PLUS, 13.0).color(t.muted_foreground)),
        t.chip_fill,
    )
    .on_press(|s: &mut ShellState| {
        s.extras_menu_open = !s.extras_menu_open;
    })
}

fn input_editor(s: &ShellState, t: &Synara, placeholder: &str, min_lines: usize, max_lines: usize) -> El {
    let placeholder_color = if s.dark_theme {
        crate::theme::c("#666666")
    } else {
        t.muted_foreground
    };
    let field = text_input(&s.prompt, type_::BODY)
        .key("prompt")
        .label("Message composer")
        .w_full()
        .placeholder(placeholder, placeholder_color)
        .on_edit(|s: &mut ShellState| &mut s.prompt)
        .on_submit(|s: &mut ShellState, _tx| {
            let text = s.prompt.text.clone();
            if !text.trim().is_empty() {
                s.prompt = rune::TextEdit::new("");
                crate::commands::send(crate::commands::ShellCommand::SendMessage(text));
            }
        });
    rune::auto_grow(field, min_lines, max_lines).grow(1.0)
}

fn pill_composer(s: &ShellState, t: &Synara) -> El {
    // upstream in-thread composer: ONE card contains both the input pill row and
    // the strip below (runtime mode accent left, model chip right).
    let pill = row().key("composer-pill")
        .w_full()
        .min_h(40.0)
        .pl(8.0)
        .pr(6.0)
        .py(5.0)
        .gap(6.0)
        .items_center()
        .fill(t.card)
        .radius(20.0)
        .border(1.0, t.border)
        .child(plus_button(t))
        .child(input_editor(s, t, if s.working { "Ask for follow-up changes" } else { "Do anything in Synara" }, 1, 6))
        .child(send_button(s, t));
    let strip = row().key("composer-strip")
        .w_full()
        .px(10.0)
        .py(6.0)
        .items_center()
        .child(
            crate::motion::interactive_button(
                row().key("runtime-mode-chip")
                    .role("button")
                    .label("Runtime mode")
                    .px(6.0)
                    .py(3.0)
                    .radius(7.0)
                    .gap(4.0)
                    .items_center()
                    .child(rune::icon(&crate::central_icons::CI_SHIELD_ALERT, 12.0).color(t.accent_orange))
                    .child(text(if s.runtime_mode == "approval-required" { "Approval required".to_string() } else { "Full access".to_string() }).font(type_::LABEL).color(t.accent_orange))
                    .child(rune::icon(&CHEVRON_DOWN, 10.0).color(t.accent_orange)),
                t.chip_fill,
            )
            .on_press(|s: &mut ShellState| {
                s.runtime_menu_open = !s.runtime_menu_open;
            }),
        )
        .child(el().key("strip-spacer").grow(1.0))
        .child(
            row().key("strip-right").gap(8.0).items_center()
                .child(model_chip(s, t))
                .child(if s.surface == "chat" && s.selected_thread.is_some() { context_meter(t) } else { el().key("context-meter-empty").into() }),
        );
    // upstream: the pill and the strip both live inside one outer surface card
    // (near-white fill, hairline border, large radius); the pill itself is a
    // lighter inset.
    col().key("composer-column")
        .w_full()
        .child(
            col().key("composer-outer")
                .w_full()
                .fill(t.composer_outer_fill(s.dark_theme))
                .border(1.0, t.border)
                .radius(22.0)
                .px(6.0)
                .py(6.0)
                .child(row().key("pill-row").child(pill))
                .child(strip),
        )
}

fn block_composer(s: &ShellState, t: &Synara) -> El {
    // upstream home/empty-state composer: three rows inside the card —
    // project/branch + workspace row, editor row with change-model hint,
    // footer row with + / full-access / model chip / send.
    let mut chips = row().key("composer-attachments").px(12.0).pb(2.0).gap(6.0).items_center();
    let mut has_chips = false;
    for (i, name) in s.attachments.iter().enumerate() {
        has_chips = true;
        let nm = name.clone();
        chips = chips.child(
            crate::motion::chip_motion(
                crate::motion::interactive_button(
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
                        ),
                    t.button_secondary_hover,
                ),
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
        .pt(12.0)
        .pb(6.0)
        .min_h(74.0)
        .items_start()
        .child(input_editor(s, t, "Do anything in Synara", 2, 8));

    let runtime_color = if s.dark_theme {
        crate::theme::c("#e07b42")
    } else {
        t.accent_orange
    };
    let footer = row().key("composer-footer")
        .px(12.0)
        .pt(4.0)
        .pb(10.0)
        .gap(10.0)
        .items_center()
        .child(
            crate::motion::interactive_button(
                el().key("composer-plus")
                    .role("button")
                    .label("Add attachment")
                    .size(28.0, 28.0)
                    .center()
                    .fill(if s.dark_theme { crate::theme::c("#242424") } else { t.chip_fill })
                    .radius(9999.0)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::PLUS, 13.0)
                            .color(if s.dark_theme { crate::theme::c("#d4d4d4") } else { t.muted_foreground }),
                    ),
                t.button_secondary_hover,
            )
            .on_press(|s: &mut ShellState| {
                s.extras_menu_open = !s.extras_menu_open;
            }),
        )
        .child(
            crate::motion::interactive_button(
                row().key("runtime-mode-chip")
                    .role("button")
                    .label("Runtime mode")
                    .px(6.0)
                    .py(4.0)
                    .radius(7.0)
                    .gap(5.0)
                    .items_center()
                    .child(rune::icon(&crate::central_icons::CI_SHIELD_ALERT, 13.0).color(runtime_color))
                    .child(
                        text(if s.runtime_mode == "approval-required" {
                            "Approval required".to_string()
                        } else {
                            "Full access".to_string()
                        })
                        .font(type_::LABEL)
                        .color(runtime_color),
                    )
                    .child(
                        rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(runtime_color),
                    ),
                t.chip_fill,
            )
            .on_press(|s: &mut ShellState| {
                s.runtime_menu_open = !s.runtime_menu_open;
            }),
        )
        .child(el().key("footer-spacer").grow(1.0))
        .child(
            row().key("footer-right").gap(8.0).items_center()
                .child(model_chip(s, t))
                .child(if s.surface == "chat" && s.selected_thread.is_some() { context_meter(t) } else { el().key("context-meter-empty").into() }),
        )
        .child(send_button(s, t));

    // upstream home composer: a slim project-chip card sits above the input
    // card — folder icon plus "Work in a project" or the picked project and path.
    // upstream: the composer chip targets the active workspace project —
    // pseudo-projects (kind chat/group) never qualify.
    let proj0 = s.projects.iter().find(|p| p.kind == "project").map(|p| (p.name.clone(), p.root.clone()));
    let (pname, _proot) = proj0.clone().unwrap_or_default();
    let proj_chip = row().key("composer-projchip")
        .w_full()
        .h(38.0)
        .px(14.0)
        .gap(8.0)
        .items_center()
        .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 13.0).color(t.muted_foreground))
        .child(
            text(if pname.is_empty() { "Work in a project".to_string() } else { pname.clone() })
                .font(if pname.is_empty() { type_::LABEL } else { rune::TextStyle::new(13.0, 600.0) })
                .color(if pname.is_empty() { t.muted_foreground } else { t.foreground }),
        )
        .child(if pname.is_empty() {
            el().key("projchip-none").w(0.0).into()
        } else {
            // upstream trailing: clock glyph + "Temporary" (the default thread mode)
            row().key("projchip-mode")
                .grow(1.0)
                .items_center()
                .justify_end()
                .gap(5.0)
                .child(rune::icon(&crate::central_icons::CI_CLOCK, 12.0).color(t.muted_foreground))
                .child(text("Temporary".to_string()).font(type_::LABEL).color(t.muted_foreground))
                .into()
        });
    let outer_fill = if s.dark_theme {
        crate::theme::c("#151515")
    } else {
        t.composer_outer_fill(false)
    };
    let outer_border = if s.dark_theme {
        crate::theme::c("#ffffff12")
    } else {
        t.border
    };
    let inner_border = if s.dark_theme {
        crate::theme::c("#ffffff0e")
    } else {
        t.border
    };
    // Electron two-layer concentric home composer: outer #151515 shell (radius 20)
    // holding the project header + inner elevated #171717 editor card (radius 15, inset 5px).
    col().key("composer-column")
        .w_full()
        .child(
            col().key("composer-outer")
                .w_full()
                .fill(outer_fill)
                .border(1.0, outer_border)
                .radius(COMPOSER_RADIUS)
                .px(5.0)
                .pb(5.0)
                .child(proj_chip)
                .child(
                    col().key("composer-surface")
                        .w_full()
                        .fill(t.card)
                        .border(1.0, inner_border)
                        .radius(15.0)
                        .child(attach_row)
                        .child(editor)
                        .child(footer),
                ),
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
