//! Model picker popover, 1:1 with upstream ComposerModelPicker (Electron `main`):
//! a 296px frosted panel anchored to the composer chip (side top, align start) with:
//! - icon tab strip (filled star + provider SVG tabs + `+`) with bottom hairline & active accent bar
//! - 32px borderless search row with bottom hairline
//! - 28px model rows (`rounded-lg`, `⌘1..9` kbd pills, SVG star toggles, no phantom leading gap)
//! - effort footer with fast-mode toggle, centered accent label, reset button, and chunky iOS-style
//!   24px stepped pill slider with 5 stop marks and edge-aligned circular thumb.

use crate::state::ShellState;
use crate::theme::Synara;
use crate::type_scale::type_;
use rune::{Color, El, TextStyle, col, el, row, text, text_input};
use rune_kit::Kit;

pub const PICKER_W: f32 = 296.0;
const ROW_H: f32 = 28.0;

static ICON_STAR_FILLED: &rune::Icon = &rune::Icon {
    name: "star-filled",
    view: 24.0,
    body: r##"<path fill="currentColor" d="M12 2.5l2.92 5.92 6.53.95-4.72 4.6 1.11 6.5L12 17.4l-5.84 3.07 1.11-6.5-4.72-4.6 6.53-.95L12 2.5z" />"##,
};

static ICON_PLUS: &rune::Icon = &rune::Icon {
    name: "plus-thin",
    view: 24.0,
    body: r##"<path fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" d="M12 5v14M5 12h14" />"##,
};

pub(crate) static ICON_ZAP: &rune::Icon = &rune::Icon {
    name: "zap",
    view: 24.0,
    body: r##"<path fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" d="M13 2L4 14h7l-1 8 10-12h-7l0-8z" />"##,
};

fn star_icon(filled: bool, t: &Synara) -> El {
    if filled {
        rune::icon(ICON_STAR_FILLED, 13.0).color(t.accent_blue).into()
    } else {
        rune::icon(&crate::central_icons::CI_STAR, 13.0)
            .color(t.muted_foreground.alpha(0.65))
            .into()
    }
}

pub fn provider_tabs(s: &ShellState) -> Vec<String> {
    let mut tabs = vec!["starred".to_string()];
    for m in &s.models {
        if !crate::provider_enabled(s, &m.provider) {
            continue;
        }
        if !tabs.contains(&m.provider) {
            tabs.push(m.provider.clone());
        }
    }
    tabs
}

pub fn prepare_open(s: &mut ShellState) {
    let current_provider = s
        .models
        .iter()
        .find(|model| model.slug == s.model_slug)
        .map(|model| model.provider.clone())
        .unwrap_or_default();
    let starred_usable = s.starred.iter().any(|slug| {
        s.models
            .iter()
            .any(|model| &model.slug == slug && crate::provider_enabled(s, &model.provider))
    });
    let tabs = provider_tabs(s);
    s.picker_tab = if starred_usable {
        "starred".to_string()
    } else if !current_provider.is_empty()
        && crate::provider_enabled(s, &current_provider)
        && tabs.iter().any(|tab| tab == &current_provider)
    {
        current_provider
    } else {
        tabs.iter()
            .find(|tab| tab.as_str() != "starred")
            .cloned()
            .unwrap_or_else(|| "starred".to_string())
    };
    s.picker_search = rune::TextEdit::default();
}

pub fn visible_models(s: &ShellState) -> Vec<(String, String, String)> {
    let query = s.picker_search.text.trim().to_lowercase();
    let mut out = Vec::new();
    for m in &s.models {
        if !crate::provider_enabled(s, &m.provider) {
            continue;
        }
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
        out.push((
            m.provider.clone(),
            m.slug.clone(),
            crate::composer::display_name(&raw),
        ));
    }
    out
}

fn tab_strip(s: &ShellState, t: &Synara) -> El {
    // upstream ComposerModelPickerTabs: StarFilledIcon + provider SVG tabs + PlusIcon,
    // 28px tab buttons with 2px accent underline flush on the bottom hairline.
    let mut strip = row()
        .key("picker-tabs")
        .w_full()
        .px(6.0)
        .pt(4.0)
        .pb(3.0)
        .gap(2.0)
        .items_center();

    let starred_active = s.picker_tab == "starred";
    let starred_bar: El = if starred_active {
        crate::motion::sliding_indicator(
            el().key("picker-active-tab-bar")
                .w(16.0)
                .h(2.0)
                .radius(1.0)
                .fill(t.accent_orange),
            "picker-active-tab",
        )
    } else {
        el().key("tab-starred-bar-off").w(16.0).h(2.0)
    };
    strip = strip.child(
        crate::motion::interactive_button(
            el().key("tab-starred")
                .role("button")
                .label("Starred models")
                .w(28.0)
                .h(28.0)
                .radius(8.0)
                .center()
                .child(
                    col().key("tab-starred-col")
                        .items_center()
                        .gap(3.0)
                        .child(
                            el().key("tab-starred-ic")
                                .size(22.0, 20.0)
                                .center()
                                .child(
                                    rune::icon(ICON_STAR_FILLED, 13.0).color(if starred_active {
                                        t.foreground
                                    } else {
                                        t.muted_foreground.alpha(0.70)
                                    }),
                                ),
                        )
                        .child(starred_bar),
                ),
            t.button_secondary_hover,
        )
        .on_press(|s: &mut ShellState| {
            s.picker_tab = "starred".to_string();
        }),
    );

    let mut providers: Vec<String> = Vec::new();
    for m in &s.models {
        if !crate::provider_enabled(s, &m.provider) {
            continue;
        }
        if !providers.contains(&m.provider) {
            providers.push(m.provider.clone());
        }
    }
    for p in providers {
        let active = s.picker_tab == p;
        let p2 = p.clone();
        let ic_color = if active {
            t.foreground
        } else {
            t.muted_foreground.alpha(0.70)
        };
        let glyph: El = if let Some(icon) = crate::provider_icons::named(&p) {
            rune::icon(icon, 14.0).color(ic_color).into()
        } else {
            text(p.chars().next().unwrap_or('?').to_uppercase().to_string())
                .font(type_::LABEL)
                .color(ic_color)
                .into()
        };
        let bar: El = if active {
            crate::motion::sliding_indicator(
                el().key("picker-active-tab-bar")
                    .w(16.0)
                    .h(2.0)
                    .radius(1.0)
                    .fill(t.accent_orange),
                "picker-active-tab",
            )
        } else {
            el().key(format!("tabbar-off-{p}")).w(16.0).h(2.0)
        };
        strip = strip.child(
            crate::motion::interactive_button(
                el().key(format!("tab-{p}"))
                    .role("button")
                    .label(format!("{p} models"))
                    .w(28.0)
                    .h(28.0)
                    .radius(8.0)
                    .center()
                    .child(
                        col().key(format!("tabcol-{p}"))
                            .items_center()
                            .gap(3.0)
                            .child(
                                el().key(format!("tabic-{p}"))
                                    .size(22.0, 20.0)
                                    .center()
                                    .child(glyph),
                            )
                            .child(bar),
                    ),
                t.button_secondary_hover,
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
                    .size(28.0, 28.0)
                    .radius(8.0)
                    .center()
                    .child(rune::icon(ICON_PLUS, 14.0).color(t.muted_foreground.alpha(0.75))),
                t.button_secondary_hover,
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
    let mut rows = col()
        .key("picker-rows")
        .w_full()
        .gap(1.0)
        .px(4.0)
        .py(4.0)
        .max_h(230.0)
        .min_h(0.0)
        .shrink()
        .scroll(rune::ScrollSpec::default());
    let kbd_font = TextStyle::new(10.0, 500.0).lh(12.0);
    let mut idx = 0usize;
    for m in &s.models {
        if !crate::provider_enabled(s, &m.provider) {
            continue;
        }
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
        idx += 1;
        let slug = m.slug.clone();
        let raw = if m.name.is_empty() {
            m.slug.clone()
        } else {
            m.name.clone()
        };
        let name = crate::composer::display_name(&raw);
        let selected = s.model_slug == m.slug;
        let starred = s.starred.contains(&m.slug);
        let hint = if idx < 10 {
            if cfg!(target_os = "macos") { format!("⌘{idx}") } else { format!("Ctrl+{idx}") }
        } else {
            String::new()
        };
        let show_provider_icon = s.picker_tab == "starred";
        let mut r = row()
            .key(format!("row-{slug}"))
            .role("button")
            .label(format!("model {name}"))
            .w_full()
            .h(ROW_H)
            .px(8.0)
            .gap(6.0)
            .items_center()
            .radius(8.0)
            .fill(if selected {
                t.button_secondary_hover
            } else {
                Color::TRANSPARENT
            });
        if show_provider_icon {
            if let Some(icon) = crate::provider_icons::named(&m.provider) {
                r = r.child(rune::icon(icon, 13.0).color(t.muted_foreground));
            }
        }
        r = r.child(
            el().key(format!("txt-{slug}"))
                .grow(1.0)
                .shrink()
                .child(
                    text(name.clone())
                        .font(type_::BODY)
                        .color(t.foreground)
                        .truncate(),
                ),
        );
        if !hint.is_empty() {
            r = r.child(
                el().key(format!("kbd-{slug}"))
                    .h(16.0)
                    .px(4.5)
                    .center()
                    .radius(4.0)
                    .fill(t.chip_fill)
                    .child(text(hint).font(kbd_font).color(t.muted_foreground)),
            );
        }
        r = r.child(
            crate::motion::interactive_button(
                el().key(format!("star-{slug}"))
                    .role("button")
                    .label(format!("star {name}"))
                    .size(22.0, 22.0)
                    .radius(6.0)
                    .center()
                    .child(star_icon(starred, t)),
                t.button_secondary_hover,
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
        );
        rows = rows.child(
            crate::motion::interactive_row(r, t.button_secondary_hover).on_press({
                let provider = m.provider.clone();
                let slug3 = slug.clone();
                let display = name.clone();
                move |s: &mut ShellState| {
                    crate::commit_model_selection(s, &provider, &slug3, &display);
                    s.picker_open = false;
                }
            }),
        );
    }
    rows
}

fn chunky_effort_slider(s: &ShellState, t: &Synara) -> El {
    // Electron ui/slider.tsx `size="large" showStepMarks`:
    // 24px-tall rounded-full track, 26px edge-aligned circular white thumb,
    // accent fill hidden at step 0, and 5 discrete 4px step dots inside the track.
    const TRACK_W: f32 = 272.0;
    const TRACK_H: f32 = 24.0;
    const THUMB_D: f32 = 26.0;
    const STEPS: usize = 5;
    let active = s.effort.min(STEPS - 1);
    let travel = TRACK_W - THUMB_D;
    let frac = active as f32 / (STEPS - 1) as f32;
    let thumb_x = frac * travel;
    let fill_w = if active == 0 {
        0.0
    } else {
        (thumb_x + THUMB_D).min(TRACK_W)
    };

    let track_bg = t.foreground.alpha(0.12);
    let mut marks_layer = el().key("effort-marks").w(TRACK_W).h(TRACK_H);
    for i in 0..STEPS {
        let f = i as f32 / (STEPS - 1) as f32;
        let dot_cx = THUMB_D * 0.5 + f * travel;
        let dot_color = if i <= active && active > 0 {
            Color::WHITE.alpha(0.60)
        } else {
            t.foreground.alpha(0.28)
        };
        marks_layer = marks_layer.child(
            el().key(format!("effort-dot-{i}"))
                .pin(Some(dot_cx - 2.0), Some((TRACK_H - 4.0) * 0.5), None, None)
                .size(4.0, 4.0)
                .radius(2.0)
                .fill(dot_color),
        );
    }

    // 5 full-height hit zones so clicking any stop snaps the effort level cleanly.
    let seg_w = TRACK_W / STEPS as f32;
    let mut hits = row()
        .key("effort-slider-hits")
        .w(TRACK_W)
        .h(THUMB_D)
        .items_center();
    for i in 0..STEPS {
        let lbl = crate::composer::EFFORTS[i];
        hits = hits.child(
            el().key(format!("effort-stop-{i}"))
                .role("button")
                .label(format!("Effort {lbl}"))
                .w(seg_w)
                .h(THUMB_D)
                .on_press(move |s: &mut ShellState| {
                    s.effort = i;
                }),
        );
    }

    let thumb_border = if s.ui_dark_theme() {
        Color::BLACK.alpha(0.35)
    } else {
        Color::BLACK.alpha(0.14)
    };
    let thumb = el()
        .key("effort-thumb")
        .pin(Some(thumb_x), Some(0.0), None, None)
        .size(THUMB_D, THUMB_D)
        .radius(THUMB_D * 0.5)
        .fill(Color::WHITE)
        .border(1.0, thumb_border)
        .shadow(1.5, 4.0, Color::BLACK.alpha(0.22));

    let mut track_stack = el()
        .key("effort-slider")
        .w(TRACK_W)
        .h(THUMB_D)
        .child(
            el().key("effort-track-bg")
                .pin(Some(0.0), Some(1.0), None, None)
                .w(TRACK_W)
                .h(TRACK_H)
                .radius(TRACK_H * 0.5)
                .fill(track_bg),
        );
    if fill_w > 0.0 {
        track_stack = track_stack.child(
            el().key("effort-track-fill")
                .pin(Some(0.0), Some(1.0), None, None)
                .w(fill_w)
                .h(TRACK_H)
                .radius(TRACK_H * 0.5)
                .fill(t.accent_orange),
        );
    }
    track_stack
        .child(
            el().key("effort-marks-wrap")
                .pin(Some(0.0), Some(1.0), None, None)
                .w(TRACK_W)
                .h(TRACK_H)
                .child(marks_layer),
        )
        .child(thumb)
        .child(hits)
}

fn effort_footer(s: &ShellState, t: &Synara) -> El {
    // upstream ComposerEffortSliderCard: fast-mode zap toggle left (24x24), centered accent
    // effort label, reset button right (dimmed when at default), chunky 24px stepped slider below.
    let label = crate::composer::EFFORTS[s.effort.min(4)];
    let can_reset = s.effort != 2 || s.fast_mode;
    col()
        .key("picker-effort")
        .w_full()
        .px(12.0)
        .pt(6.0)
        .pb(10.0)
        .gap(6.0)
        .child(
            row().key("effort-head")
                .w_full()
                .items_center()
                .child(
                    crate::motion::interactive_button(
                        el().key("effort-fast-mode")
                            .role("button")
                            .label(if s.fast_mode {
                                "Disable fast mode"
                            } else {
                                "Enable fast mode"
                            })
                            .size(24.0, 24.0)
                            .radius(8.0)
                            .center()
                            .fill(if s.fast_mode {
                                t.chip_fill
                            } else {
                                Color::TRANSPARENT
                            })
                            .child(rune::icon(ICON_ZAP, 14.0).color(if s.fast_mode {
                                t.accent_orange
                            } else {
                                t.muted_foreground.alpha(0.75)
                            })),
                        t.button_secondary_hover,
                    )
                    .on_press(|s: &mut ShellState| {
                        s.fast_mode = !s.fast_mode;
                    }),
                )
                .child(el().key("effort-sp").grow(1.0))
                .child(
                    el().key("effort-label-wrap")
                        .w(80.0)
                        .center()
                        .child(
                            text(label.to_string())
                                .font(TextStyle::new(12.5, 500.0).lh(16.0))
                                .color(t.accent_blue),
                        ),
                )
                .child(el().key("effort-sp2").grow(1.0))
                .child(
                    crate::motion::interactive_button(
                        el().key("effort-reset")
                            .role("button")
                            .label("Reset effort")
                            .size(24.0, 24.0)
                            .radius(8.0)
                            .center()
                            .child(
                                rune::icon(&crate::central_icons::CI_UNDO, 14.0).color(
                                    t.muted_foreground.alpha(if can_reset { 0.75 } else { 0.35 }),
                                ),
                            ),
                        t.button_secondary_hover,
                    )
                    .on_press(|s: &mut ShellState| {
                        s.effort = 2; // Medium
                        s.fast_mode = false;
                    }),
                ),
        )
        .child(chunky_effort_slider(s, t))
}

pub fn picker_panel(s: &ShellState, t: &Synara, k: &Kit) -> El {
    let search_placeholder = if s.picker_tab == "starred" {
        "Search starred…"
    } else {
        "Search models…"
    };
    let body = col()
        .key("picker-panel")
        .w(PICKER_W)
        .child(tab_strip(s, t))
        .child(el().key("picker-tabs-divider").w_full().h(1.0).fill(t.border))
        .child(
            row().key("picker-search")
                .w_full()
                .h(32.0)
                .px(12.0)
                .gap(8.0)
                .items_center()
                .child(
                    rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 13.5)
                        .color(t.muted_foreground.alpha(0.55)),
                )
                .child(
                    text_input(&s.picker_search, type_::BODY)
                        .key("picker-search-input")
                        .label("Search models")
                        .w_full()
                        .on_edit(|s: &mut ShellState| &mut s.picker_search)
                        .placeholder(search_placeholder, t.muted_foreground.alpha(0.55)),
                ),
        )
        .child(
            el().key("picker-search-divider")
                .w_full()
                .h(1.0)
                .fill(t.border),
        )
        .child(model_rows(s, t))
        .child(el().key("picker-divider").w_full().h(1.0).fill(t.border))
        .child(effort_footer(s, t));
    crate::motion::popover_motion(rune_kit::popover::raised(k, body, 12.0))
}

pub fn picker_overlay(s: &ShellState, t: &Synara, k: &Kit) -> El {
    if !s.picker_open {
        return el().key("picker-none");
    }
    // Anchored to `model-chip` via Rune's FloatingPlacement: automatic flip +
    // viewport clamping, positioned above the chip's start edge with a 4px gap.
    rune_kit::popover::anchored(
        k,
        picker_panel(s, t, k),
        "model-chip",
        rune_kit::Placement::TopStart,
        4.0,
    )
}
