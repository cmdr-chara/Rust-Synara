//! Model picker popover, 1:1 with upstream ComposerModelPicker: a 296px panel
//! anchored to the composer chip (side top, align start), search input, model
//! rows with star toggles and keyboard hints, and the effort footer.

use crate::state::ShellState;
use crate::theme::Synara;
use rune::tok::type_;
use rune::{Color, El, col, el, row, text, text_input};
use rune_kit::Kit;

pub const PICKER_W: f32 = 296.0;
const ROW_H: f32 = 28.0;

fn star_icon(filled: bool, t: &Synara) -> El {
    text(if filled { "★".to_string() } else { "☆".to_string() })
        .font(type_::LABEL)
        .color(if filled { t.accent_blue } else { t.muted_foreground })
}

pub fn provider_tabs(s: &ShellState) -> Vec<String> {
    let mut tabs = vec!["starred".to_string()];
    for m in &s.models {
        if !tabs.contains(&m.provider) {
            tabs.push(m.provider.clone());
        }
    }
    tabs
}

pub fn visible_models(s: &ShellState) -> Vec<(String, String)> {
    let query = s.picker_search.text.trim().to_lowercase();
    let mut out = Vec::new();
    for m in &s.models {
        if s.picker_tab == "starred" {
            if !s.starred.contains(&m.slug) && query.is_empty() {
                continue;
            }
        } else if m.provider != s.picker_tab {
            continue;
        }
        if !query.is_empty()
            && !m.name.to_lowercase().contains(&query)
            && !m.slug.to_lowercase().contains(&query)
        {
            continue;
        }
        let raw = if m.name.is_empty() {
            m.slug.clone()
        } else {
            m.name.clone()
        };
        out.push((m.slug.clone(), crate::composer::display_name(&raw)));
    }
    out
}

fn tab_strip(s: &ShellState, t: &Synara) -> El {
    // upstream: starred tab + one SVG icon tab per configured provider + "+" add button
    let mut strip = row().key("picker-tabs")
        .w_full()
        .px(6.0)
        .gap(2.0)
        .items_center();
    let starred_active = s.picker_tab == "starred";
    let starred_bar: El = if starred_active {
        crate::motion::sliding_indicator(
            el().key("picker-active-tab-bar")
                .w(14.0)
                .h(2.0)
                .radius(1.0)
                .fill(t.accent_orange),
            "picker-active-tab",
        )
    } else {
        el().key("tab-starred-bar-off").w(14.0).h(2.0)
    };
    strip = strip.child(
        crate::motion::interactive_button(
            el().key("tab-starred")
                .role("button")
                .label("Starred models")
                .w(26.0)
                .h(28.0)
                .radius(6.0)
                .center()
                .child(
                    col().key("tab-starred-col")
                        .items_center()
                        .gap(2.0)
                        .child(
                            el().key("tab-starred-ic")
                                .size(22.0, 20.0)
                                .center()
                                .radius(6.0)
                                .child(
                                    rune::icon(&crate::central_icons::CI_STAR, 12.0)
                                        .color(if starred_active { t.foreground } else { t.muted_foreground }),
                                ),
                        )
                        .child(starred_bar),
                ),
            t.chip_fill,
        )
        .on_press(|s: &mut ShellState| {
            s.picker_tab = "starred".to_string();
        }),
    );
    let mut providers: Vec<String> = Vec::new();
    for m in &s.models {
        if !providers.contains(&m.provider) {
            providers.push(m.provider.clone());
        }
    }
    for p in providers {
        let active = s.picker_tab == p;
        let p2 = p.clone();
        let ic_color = if active { t.foreground } else { t.muted_foreground };
        let glyph: El = if let Some(icon) = crate::provider_icons::named(&p) {
            rune::icon(icon, 13.0).color(ic_color).into()
        } else {
            text(p.chars().next().unwrap_or('?').to_uppercase().to_string())
                .font(type_::LABEL)
                .color(ic_color)
                .into()
        };
        let bar: El = if active {
            crate::motion::sliding_indicator(
                el().key("picker-active-tab-bar")
                    .w(14.0)
                    .h(2.0)
                    .radius(1.0)
                    .fill(t.accent_orange),
                "picker-active-tab",
            )
        } else {
            el().key(format!("tabbar-off-{p}")).w(14.0).h(2.0)
        };
        strip = strip.child(
            crate::motion::interactive_button(
                el().key(format!("tab-{p}"))
                    .role("button")
                    .label(format!("{p} models"))
                    .w(26.0)
                    .h(28.0)
                    .radius(6.0)
                    .center()
                    .child(
                        col().key(format!("tabcol-{p}"))
                            .items_center()
                            .gap(2.0)
                            .child(
                                el().key(format!("tabic-{p}"))
                                    .size(22.0, 20.0)
                                    .center()
                                    .radius(6.0)
                                    .child(glyph),
                            )
                            .child(bar),
                    ),
                t.chip_fill,
            )
            .on_press(move |s: &mut ShellState| {
                s.picker_tab = p2.clone();
            }),
        );
    }
    strip
        .child(el().key("tabs-spacer").grow(1.0))
        .child(
            crate::motion::interactive_button(
                el().key("tab-add")
                    .role("button")
                    .label("Add provider")
                    .size(26.0, 26.0)
                    .radius(6.0)
                    .center()
                    .child(text("+".to_string()).font(type_::BODY).color(t.muted_foreground)),
                t.chip_fill,
            )
            .on_press(|s: &mut ShellState| {
                s.picker_open = false;
                s.surface = "settings".to_string();
                s.settings_section = "providers".to_string();
            }),
        )
}

fn model_rows(s: &ShellState, t: &Synara) -> El {
    let query = s.picker_search.text.trim().to_lowercase();
    let mut rows = col().key("picker-rows").w_full().gap(1.0).px(6.0)
        .max_h(230.0)
        .min_h(0.0)
        .shrink()
        .scroll(rune::ScrollSpec::default());
    let mut idx = 0usize;
    for m in &s.models {
        if s.picker_tab == "starred" {
            if !s.starred.contains(&m.slug) && query.is_empty() {
                continue;
            }
        } else if m.provider != s.picker_tab {
            continue;
        }
        if !query.is_empty() && !m.name.to_lowercase().contains(&query) && !m.slug.to_lowercase().contains(&query) {
            continue;
        }
        idx += 1;
        let slug = m.slug.clone();
        let raw = if m.name.is_empty() { m.slug.clone() } else { m.name.clone() };
        let name = crate::composer::display_name(&raw);
        let selected = s.model_slug == m.slug;
        let starred = s.starred.contains(&m.slug);
        let hint = if idx < 10 { format!("⌘{idx}") } else { String::new() };
        let show_provider_icon = s.picker_tab == "starred";
        let provider_glyph: El = if show_provider_icon {
            if let Some(icon) = crate::provider_icons::named(&m.provider) {
                rune::icon(icon, 12.0).color(t.muted_foreground).into()
            } else {
                el().key(format!("pnone-{slug}")).w(0.0).into()
            }
        } else {
            el().key(format!("pnone-{slug}")).w(0.0).into()
        };
        rows = rows.child(
            crate::motion::interactive_row(
                row().key(format!("row-{slug}"))
                    .role("button")
                    .label(format!("model {name}"))
                    .w_full()
                    .h(ROW_H)
                    .px(6.0)
                    .gap(6.0)
                    .items_center()
                    .radius(6.0)
                    .fill(if selected { t.chip_fill } else { Color::TRANSPARENT })
                    .child(provider_glyph)
                    .child(
                        el().key(format!("txt-{slug}"))
                            .grow(1.0)
                            .shrink()
                            .child(text(name.clone()).font(type_::BODY).color(t.foreground).truncate()),
                    )
                    .child(
                        el().key(format!("kbd-{slug}"))
                            .px(6.0)
                            .py(1.5)
                            .radius(5.0)
                            .fill(t.chip_fill)
                            .child(text(hint).font(type_::LABEL).color(t.muted_foreground)),
                    )
                    .child(
                        crate::motion::interactive_button(
                            el().key(format!("star-{slug}"))
                                .role("button")
                                .label(format!("star {name}"))
                                .size(20.0, 20.0)
                                .radius(5.0)
                                .center()
                                .child(star_icon(starred, t)),
                            t.chip_fill,
                        )
                        .on_press({
                            let slug2 = slug.clone();
                            move |s: &mut ShellState| {
                                if let Some(pos) = s.starred.iter().position(|x| x == &slug2) {
                                    s.starred.remove(pos);
                                } else {
                                    s.starred.push(slug2.clone());
                                }
                            }
                        }),
                    ),
                t.chip_fill,
            )
            .on_press({
                let slug3 = slug.clone();
                let display = name.clone();
                move |s: &mut ShellState| {
                    s.model_explicit = true;
                    s.model_slug = slug3.clone();
                    s.model_name = display.clone();
                    s.picker_open = false;
                }
            }),
        );
    }
    rows
}

fn effort_footer(s: &ShellState, t: &Synara, k: &Kit) -> El {
    // upstream slider card: fast-mode zap toggle left, stabilized effort label
    // centered, reset button right, stepped slider below (5 steps).
    let label = crate::composer::EFFORTS[s.effort.min(4)];
    col().key("picker-effort")
        .w_full()
        .px(10.0)
        .py(8.0)
        .gap(6.0)
        .child(
            row().key("effort-head")
                .w_full()
                .items_center()
                .child(
                    crate::motion::interactive_button(
                        el().key("effort-fast-mode")
                            .role("button")
                            .label(if s.fast_mode { "Disable fast mode" } else { "Enable fast mode" })
                            .size(20.0, 20.0)
                            .radius(5.0)
                            .center()
                            .fill(if s.fast_mode { t.chip_fill } else { Color::TRANSPARENT })
                            .child(
                                text("⚡".to_string())
                                    .font(type_::LABEL)
                                    .color(if s.fast_mode { t.accent_orange } else { t.muted_foreground }),
                            ),
                        t.chip_fill,
                    )
                    .on_press(|s: &mut ShellState| {
                        s.fast_mode = !s.fast_mode;
                    }),
                )
                .child(el().key("effort-sp").grow(1.0))
                .child(
                    el().key("effort-label-wrap")
                        .w(64.0)
                        .center()
                        .child(
                            text(label.to_string())
                                .font(type_::LABEL)
                                .color(t.accent_blue),
                        ),
                )
                .child(el().key("effort-sp2").grow(1.0))
                .child(
                    crate::motion::interactive_button(
                        el().key("effort-reset")
                            .role("button")
                            .label("Reset effort")
                            .size(20.0, 20.0)
                            .radius(5.0)
                            .center()
                            .child(
                                text("↺".to_string())
                                    .font(type_::LABEL)
                                    .color(t.muted_foreground),
                            ),
                        t.chip_fill,
                    )
                    .on_press(|s: &mut ShellState| {
                        s.effort = 2; // Medium
                        s.fast_mode = false;
                    }),
                ),
        )
        .child(
            rune_kit::Slider::new("effort-slider", s.effort as f32)
                .range(0.0..=4.0)
                .step(1.0)
                .hide_label()
                .fill()
                .on_change(|s: &mut ShellState, v: f32, _done| {
                    s.effort = v.round().clamp(0.0, 4.0) as usize;
                })
                .build(k),
        )
}

pub fn picker_panel(s: &ShellState, t: &Synara, k: &Kit) -> El {
    crate::motion::popover_motion(
        col().key("picker-panel")
            .w(PICKER_W)
            .fill(t.card.alpha(0.70))
            .border(1.0, t.border)
            .radius(12.0)
            .py(6.0)
            .gap(4.0)
            .child(tab_strip(s, t))
            .child(
                row().key("picker-search")
                    .px(10.0)
                    .py(2.0)
                    .gap(6.0)
                    .items_center()
                    .child(
                        rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 11.0)
                            .color(t.muted_foreground),
                    )
                    .child(
                        text_input(&s.picker_search, type_::BODY)
                            .key("picker-search-input")
                            .label("Search models")
                            .w_full()
                            .on_edit(|s: &mut ShellState| &mut s.picker_search)
                            .placeholder("Search models…", t.muted_foreground),
                    ),
            )
            .child(model_rows(s, t))
            .child(
                el().key("picker-divider")
                    .w_full()
                    .h(1.0)
                    .fill(t.border),
            )
            .child(effort_footer(s, t, k)),
    )
}

/// Anchored overlay: upstream uses side="top" align="start" against the chip.
pub fn picker_overlay(s: &ShellState, t: &Synara, k: &Kit) -> El {
    if !s.picker_open {
        return el().key("picker-none");
    }
    rune_kit::popover::anchored(
        k,
        picker_panel(s, t, k),
        "model-chip",
        rune_kit::Placement::TopStart,
        4.0,
    )
}
