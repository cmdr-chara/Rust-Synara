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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerAccountTab {
    pub provider: String,
    pub instance_id: String,
    pub label: String,
    pub name: String,
    pub dotted: bool,
    pub accent_color: String,
}

fn provider_account_qualified_label(provider_label: &str, account_label: &str) -> String {
    if account_label.to_lowercase().contains(&provider_label.to_lowercase()) {
        account_label.to_string()
    } else {
        format!("{provider_label} · {account_label}")
    }
}

pub fn account_tabs(s: &ShellState) -> Vec<PickerAccountTab> {
    let mut providers: Vec<String> = Vec::new();
    for model in &s.models {
        if crate::provider_enabled(s, &model.provider) && !providers.contains(&model.provider) {
            providers.push(model.provider.clone());
        }
    }
    let mut tabs = Vec::new();
    for provider in providers {
        let accounts = s
            .provider_account_options
            .iter()
            .filter(|account| account.provider == provider && account.enabled)
            .collect::<Vec<_>>();
        let has_siblings = accounts.len() > 1;
        if accounts.is_empty() {
            tabs.push(PickerAccountTab {
                instance_id: provider.clone(),
                label: crate::provider_display_name(&provider).to_string(),
                provider,
                name: String::new(),
                dotted: false,
                accent_color: String::new(),
            });
            continue;
        }
        for account in accounts {
            let provider_label = crate::provider_display_name(&provider);
            let label = if has_siblings {
                provider_account_qualified_label(provider_label, &account.label)
            } else if account.is_default {
                provider_label.to_string()
            } else {
                account.label.clone()
            };
            tabs.push(PickerAccountTab {
                provider: provider.clone(),
                instance_id: account.instance_id.clone(),
                label,
                name: if has_siblings { account.label.clone() } else { String::new() },
                dotted: has_siblings && !account.is_default,
                accent_color: account.accent_color.clone(),
            });
        }
    }
    tabs
}

pub fn provider_tabs(s: &ShellState) -> Vec<String> {
    let mut tabs = vec!["starred".to_string()];
    tabs.extend(account_tabs(s).into_iter().map(|tab| tab.instance_id));
    tabs
}

pub fn prepare_open(s: &mut ShellState) {
    s.picker_tabs_scroll_x.snap(0.0);
    let current_provider = s
        .models
        .iter()
        .find(|model| model.slug == s.model_slug)
        .map(|model| model.provider.clone())
        .unwrap_or_default();
    let starred_usable = s.starred.iter().any(|preset| {
        crate::provider_enabled(s, &preset.provider) && starred_account_usable(s, preset)
    });
    let tabs = account_tabs(s);
    let active_instance_id = if current_provider.is_empty() {
        String::new()
    } else {
        crate::model_selection_instance_for_new_pick(s, &current_provider)
    };
    s.picker_tab = if starred_usable {
        "starred".to_string()
    } else if !active_instance_id.is_empty()
        && tabs.iter().any(|tab| tab.instance_id == active_instance_id)
    {
        active_instance_id
    } else {
        tabs
            .first()
            .map(|tab| tab.instance_id.clone())
            .unwrap_or_else(|| "starred".to_string())
    };
    s.picker_search = rune::TextEdit::default();
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerModelRow {
    pub key: String,
    pub provider: String,
    pub instance_id: String,
    pub slug: String,
    pub display: String,
    pub detail: String,
    pub selectable: bool,
    pub preset_index: Option<usize>,
}

fn starred_traits_label(preset: &crate::state::StarredModelPreset) -> String {
    let mut parts = Vec::new();
    if let Some(effort) = preset.effort.as_deref() {
        parts.push(crate::model_traits::runtime_effort_label(effort));
    }
    if preset.fast_mode == Some(true) {
        parts.push("Fast".to_string());
    }
    parts.join(" · ")
}

fn starred_account_usable(s: &ShellState, preset: &crate::state::StarredModelPreset) -> bool {
    if let Some(account) = s.provider_account_options.iter().find(|account| {
        account.provider == preset.provider && account.instance_id == preset.instance_id
    }) {
        return account.enabled;
    }
    preset.instance_id == preset.provider || s.provider_account_options.is_empty()
}

fn starred_account_label(s: &ShellState, preset: &crate::state::StarredModelPreset) -> String {
    let Some(account) = s.provider_account_options.iter().find(|account| {
        account.provider == preset.provider && account.instance_id == preset.instance_id
    }) else {
        return String::new();
    };
    let has_siblings = s
        .provider_account_options
        .iter()
        .any(|candidate| {
            candidate.provider == preset.provider
                && candidate.instance_id != preset.instance_id
                && candidate.enabled
        });
    if has_siblings || !account.is_default {
        account.label.clone()
    } else {
        String::new()
    }
}

pub fn model_available_for_instance(
    s: &ShellState,
    provider: &str,
    slug: &str,
    instance_id: &str,
) -> bool {
    let key = (provider.to_string(), slug.to_string());
    s.model_instances
        .get(&key)
        .is_none_or(|instances| instances.iter().any(|instance| instance == instance_id))
}

pub fn visible_models(s: &ShellState) -> Vec<PickerModelRow> {
    let query = s.picker_search.text.trim().to_lowercase();
    let mut out = Vec::new();
    if s.picker_tab == "starred" {
        for (index, preset) in s.starred.iter().enumerate() {
            if !crate::provider_enabled(s, &preset.provider) || !starred_account_usable(s, preset)
            {
                continue;
            }
            let model = s.models.iter().find(|model| {
                model.provider == preset.provider
                    && model.slug == preset.slug
                    && model_available_for_instance(
                        s,
                        &preset.provider,
                        &preset.slug,
                        &preset.instance_id,
                    )
            });
            let raw_name = model
                .map(|model| {
                    if model.name.is_empty() {
                        model.slug.clone()
                    } else {
                        model.name.clone()
                    }
                })
                .unwrap_or_else(|| preset.slug.clone());
            let display = crate::composer::display_name(&raw_name);
            let account_label = starred_account_label(s, preset);
            if !query.is_empty()
                && !format!(
                    "{} {} {} {}",
                    raw_name, preset.slug, preset.provider, account_label
                )
                .to_lowercase()
                .contains(&query)
            {
                continue;
            }
            let selectable = model.is_some();
            let traits = starred_traits_label(preset);
            let detail = if !selectable {
                "Unavailable".to_string()
            } else {
                [account_label, traits]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            out.push(PickerModelRow {
                key: format!("row-starred-{index}"),
                provider: preset.provider.clone(),
                instance_id: preset.instance_id.clone(),
                slug: preset.slug.clone(),
                display,
                detail,
                selectable,
                preset_index: Some(index),
            });
        }
        return out;
    }

    let tabs = account_tabs(s);
    let Some(tab) = tabs
        .iter()
        .find(|tab| tab.instance_id == s.picker_tab)
        .or_else(|| tabs.first())
    else {
        return out;
    };
    for m in &s.models {
        if !crate::provider_enabled(s, &m.provider)
            || m.provider != tab.provider
            || !model_available_for_instance(s, &m.provider, &m.slug, &tab.instance_id)
        {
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
        out.push(PickerModelRow {
            key: format!("row-{}", m.slug),
            provider: m.provider.clone(),
            instance_id: tab.instance_id.clone(),
            slug: m.slug.clone(),
            display: crate::composer::display_name(&raw),
            detail: String::new(),
            selectable: true,
            preset_index: None,
        });
    }
    out.sort_by_key(|row| {
        s.model_instance_order
            .get(&(
                row.instance_id.clone(),
                row.provider.clone(),
                row.slug.clone(),
            ))
            .copied()
            .unwrap_or(usize::MAX)
    });
    out
}

pub fn select_row(s: &mut ShellState, row: &PickerModelRow) {
    if !row.selectable {
        return;
    }
    crate::commit_model_selection_for_instance(
        s,
        &row.provider,
        &row.instance_id,
        &row.slug,
        &row.display,
    );
    if let Some(index) = row.preset_index {
        if let Some(preset) = s.starred.get(index).cloned() {
            let descriptor = crate::model_traits::runtime_descriptor_for_model(
                &s.model_runtime_descriptors,
                &row.instance_id,
                &row.provider,
                &row.slug,
            );
            let mut patch = Vec::new();
            if let Some(effort) = preset.effort {
                let levels = crate::model_traits::effort_levels_for_model(
                    &row.provider,
                    &row.slug,
                    descriptor,
                );
                if levels.iter().any(|level| level.value == effort) {
                    patch.push((
                        crate::model_options::primary_effort_key(&row.provider, descriptor),
                        Some(serde_json::Value::String(effort)),
                    ));
                }
            }
            if let Some(fast_mode) = preset.fast_mode {
                if crate::model_traits::supports_fast_mode(
                    &row.provider,
                    &row.slug,
                    descriptor,
                ) {
                    patch.push((
                        "fastMode".to_string(),
                        Some(serde_json::Value::Bool(fast_mode)),
                    ));
                }
            }
            if !patch.is_empty() {
                crate::commit_model_options_patch(s, patch);
            }
        }
    }
    s.picker_open = false;
}

pub fn reveal_active_tab(s: &ShellState, tx: &mut rune::Tx) {
    if s.picker_open && !s.picker_tab.is_empty() {
        tx.scroll_into_view_in("picker-tabs-scroll", format!("tab-{}", s.picker_tab));
    }
}

fn tab_strip(s: &ShellState, t: &Synara) -> El {
    // upstream ComposerModelPickerTabs: StarFilledIcon + provider SVG tabs + PlusIcon,
    // 28px tab buttons with 2px accent underline flush on the bottom hairline.
    let strip = row()
        .key("picker-tabs")
        .w_full()
        .px(6.0)
        .pt(4.0)
        .pb(3.0)
        .gap(2.0)
        .items_center();
    let mut tabs = row()
        .key("picker-tabs-content")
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
    tabs = tabs.child(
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
        .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
            s.picker_tab = "starred".to_string();
            reveal_active_tab(s, tx);
        }),
    );

    for tab in account_tabs(s) {
        let active = s.picker_tab == tab.instance_id;
        let instance_id = tab.instance_id.clone();
        let ic_color = if active {
            t.foreground
        } else {
            t.muted_foreground.alpha(0.70)
        };
        let glyph: El = if let Some(icon) = crate::provider_icons::named(&tab.provider) {
            rune::icon(icon, 14.0).color(ic_color).into()
        } else {
            text(tab.provider.chars().next().unwrap_or('?').to_uppercase().to_string())
                .font(type_::LABEL)
                .color(ic_color)
                .into()
        };
        let accent = if tab.accent_color.is_empty() {
            Color::TRANSPARENT
        } else {
            crate::theme::c(&tab.accent_color)
        };
        let mut icon_box = el()
            .key(format!("tabic-{}", tab.instance_id))
            .size(22.0, 20.0)
            .center()
            .child(glyph);
        if tab.dotted || !tab.accent_color.is_empty() {
            icon_box = icon_box.child(
                el().key(format!("tabdot-{}", tab.instance_id))
                    .pin(Some(14.0), Some(1.0), None, None)
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(if tab.accent_color.is_empty() {
                        t.muted_foreground
                    } else {
                        accent
                    })
                    .border(1.0, t.card),
            );
        }
        let mut glyph_row = row()
            .key(format!("tabglyph-{}", tab.instance_id))
            .items_center()
            .gap(4.0)
            .child(icon_box);
        if active && !tab.name.is_empty() {
            glyph_row = glyph_row.child(
                el().key(format!("tabname-{}", tab.instance_id))
                    .max_w(80.0)
                    .shrink()
                    .child(
                        text(tab.name.clone())
                            .font(type_::UI_SM)
                            .color(t.foreground)
                            .truncate(),
                    ),
            );
        }
        let bar_color = if tab.accent_color.is_empty() {
            t.accent_orange
        } else {
            accent
        };
        let bar: El = if active {
            crate::motion::sliding_indicator(
                el().key("picker-active-tab-bar")
                    .w(16.0)
                    .h(2.0)
                    .radius(1.0)
                    .fill(bar_color),
                "picker-active-tab",
            )
        } else {
            el().key(format!("tabbar-off-{}", tab.instance_id)).w(16.0).h(2.0)
        };
        tabs = tabs.child(
            crate::motion::interactive_button(
                el().key(format!("tab-{}", tab.instance_id))
                    .role("button")
                    .label(tab.label.clone())
                    .min_w(28.0)
                    .h(28.0)
                    .px(4.0)
                    .radius(8.0)
                    .center()
                    .child(
                        col().key(format!("tabcol-{}", tab.instance_id))
                            .items_center()
                            .gap(3.0)
                            .child(glyph_row)
                            .child(bar),
                    ),
                t.button_secondary_hover,
            )
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                s.picker_tab = instance_id.clone();
                reveal_active_tab(s, tx);
            }),
        );
    }

    let scroll_x_offset = s.picker_tabs_scroll_x.clone();
    let wheel_x_offset = scroll_x_offset.clone();
    strip
        .child(
            el().key("picker-tabs-scroll")
                .grow(1.0)
                .min_w(0.0)
                .scroll_x()
                .scroll_edge_fade(24.0)
                .scroll_margin(24.0)
                .on_scroll_offset(move |pos: rune::ScrollPos| {
                    scroll_x_offset.set(pos.offset[0]);
                })
                .on_wheel_any(move |ev: rune::WheelEvent, tx: &mut rune::Tx| {
                    if ev.mods.ctrl || ev.dx != 0.0 || ev.dy == 0.0 {
                        return false;
                    }
                    let target = (wheel_x_offset.get() - ev.dy).max(0.0);
                    tx.scroll_to_with_hand(
                        "picker-tabs-scroll",
                        target,
                        0.0,
                        rune::WheelCurve::FAST_START_SPRING,
                    );
                    true
                })
                .child(tabs),
        )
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
    let levels = current_effort_levels(s);
    let runtime_effort = current_runtime_effort(s);
    let stored_effort = crate::model_options::current_effort(s);
    let current_effort = levels
        .get(crate::model_traits::selected_effort_index(
            &levels,
            stored_effort.as_deref().or(runtime_effort.as_deref()),
        ))
        .map(|level| level.value.as_str());
    let current_fast_enabled =
        current_supports_fast_mode(s) && crate::model_options::current_fast_mode_enabled(s);
    let current_provider = crate::selected_model_runtime_context(s)
        .map(|(provider, _, _, _)| provider);
    for (row_index, picker_row) in visible_models(s).into_iter().enumerate() {
        let idx = row_index + 1;
        let slug = picker_row.slug.clone();
        let name = picker_row.display.clone();
        let selected = if picker_row.preset_index.is_some() {
            s.model_slug == picker_row.slug
                && current_provider.as_deref() == Some(picker_row.provider.as_str())
                && (s.sticky_active_instance_id.is_empty()
                    || picker_row.instance_id == s.sticky_active_instance_id)
                && picker_row
                    .preset_index
                    .and_then(|index| s.starred.get(index))
                    .map(|preset| {
                        (preset.effort.is_none() || preset.effort.as_deref() == current_effort)
                            && (preset.fast_mode.is_none()
                                || preset.fast_mode == Some(current_fast_enabled))
                    })
                    .unwrap_or(false)
        } else {
            s.model_slug == picker_row.slug
                && picker_row.instance_id
                    == crate::model_selection_instance_for_new_pick(s, &picker_row.provider)
        };
        let starred = if picker_row.preset_index.is_some() {
            true
        } else {
            crate::starred_model_is_starred(
                s,
                &picker_row.provider,
                &picker_row.instance_id,
                &picker_row.slug,
            )
        };
        let hint = if idx < 10 {
            if cfg!(target_os = "macos") { format!("⌘{idx}") } else { format!("Ctrl+{idx}") }
        } else {
            String::new()
        };
        let show_provider_icon = s.picker_tab == "starred";
        let mut r = row()
            .key(picker_row.key.clone())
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
            if let Some(icon) = crate::provider_icons::named(&picker_row.provider) {
                r = r.child(rune::icon(icon, 13.0).color(t.muted_foreground));
            }
        }
        r = r.child(
            el().key(format!("txt-{}", picker_row.key))
                .grow(1.0)
                .shrink()
                .child(
                    text(name.clone())
                        .font(type_::BODY)
                        .color(if picker_row.selectable {
                            t.foreground
                        } else {
                            t.muted_foreground
                        })
                        .truncate(),
                ),
        );
        if !picker_row.detail.is_empty() {
            r = r.child(
                el().key(format!("detail-{}", picker_row.key))
                    .shrink()
                    .child(
                        text(picker_row.detail.clone())
                            .font(type_::UI_XS)
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            );
        }
        if !hint.is_empty() {
            r = r.child(
                el().key(format!("kbd-{}", picker_row.key))
                    .h(16.0)
                    .px(4.5)
                    .center()
                    .radius(4.0)
                    .fill(t.chip_fill)
                    .child(text(hint).font(kbd_font).color(t.muted_foreground)),
            );
        }
        let star_key = picker_row
            .preset_index
            .map(|index| format!("star-preset-{index}"))
            .unwrap_or_else(|| format!("star-{slug}"));
        r = r.child(
            crate::motion::interactive_button(
                el().key(star_key)
                    .role("button")
                    .label(format!("star {name}"))
                    .size(22.0, 22.0)
                    .radius(6.0)
                    .center()
                    .child(star_icon(starred, t)),
                t.button_secondary_hover,
            )
            .on_press({
                let provider = picker_row.provider.clone();
                let picker_row_instance = picker_row.instance_id.clone();
                let slug2 = picker_row.slug.clone();
                let preset_index = picker_row.preset_index;
                move |s: &mut ShellState| {
                    if let Some(index) = preset_index {
                        crate::remove_starred_preset(s, index);
                    } else {
                        crate::toggle_starred_model_for_instance(
                            s,
                            &provider,
                            &picker_row_instance,
                            &slug2,
                        );
                    }
                }
            }),
        );
        rows = rows.child(
            crate::motion::interactive_row(r, t.button_secondary_hover).on_press({
                let picker_row = picker_row.clone();
                move |s: &mut ShellState| {
                    select_row(s, &picker_row);
                }
            }),
        );
    }
    rows
}

fn current_effort_levels(s: &ShellState) -> Vec<crate::model_traits::ModelEffortLevel> {
    crate::selected_model_runtime_context(s)
        .map(|(provider, _, slug, descriptor)| {
            crate::model_traits::effort_levels_for_model(&provider, &slug, descriptor)
        })
        .unwrap_or_else(Vec::new)
}

fn current_runtime_effort(s: &ShellState) -> Option<String> {
    crate::selected_model_runtime_context(s)
        .and_then(|(_, _, _, descriptor)| descriptor)
        .and_then(crate::model_traits::descriptor_current_effort)
}

fn current_supports_fast_mode(s: &ShellState) -> bool {
    crate::selected_model_runtime_context(s)
        .map(|(provider, _, slug, descriptor)| {
            crate::model_traits::supports_fast_mode(&provider, &slug, descriptor)
        })
        .unwrap_or(false)
}

fn chunky_effort_slider(s: &ShellState, t: &Synara) -> El {
    // Electron ui/slider.tsx `size="large" showStepMarks`:
    // 24px-tall rounded-full track, 26px edge-aligned circular white thumb,
    // accent fill hidden at step 0, and 5 discrete 4px step dots inside the track.
    const TRACK_W: f32 = 272.0;
    const TRACK_H: f32 = 24.0;
    const THUMB_D: f32 = 26.0;
    let levels = current_effort_levels(s);
    if levels.is_empty() {
        return el().key("effort-slider-empty").w(TRACK_W).h(0.0);
    }
    let steps = levels.len();
    let runtime_effort = current_runtime_effort(s);
    let stored_effort = crate::model_options::current_effort(s);
    let active = crate::model_traits::selected_effort_index(
        &levels,
        stored_effort.as_deref().or(runtime_effort.as_deref()),
    );
    let travel = TRACK_W - THUMB_D;
    let denominator = steps.saturating_sub(1).max(1) as f32;
    let frac = active as f32 / denominator;
    let thumb_x = frac * travel;
    let fill_w = if active == 0 {
        0.0
    } else {
        (thumb_x + THUMB_D).min(TRACK_W)
    };

    let track_bg = t.foreground.alpha(0.12);
    let mut marks_layer = el().key("effort-marks").w(TRACK_W).h(TRACK_H);
    for i in 0..steps {
        let f = i as f32 / denominator;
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

    // Full-height hit zones: every runtime effort level is one discrete stop.
    let seg_w = TRACK_W / steps as f32;
    let mut hits = row()
        .key("effort-slider-hits")
        .w(TRACK_W)
        .h(THUMB_D)
        .items_center();
    for i in 0..steps {
        let lbl = levels[i].label.clone();
        let value = levels[i].value.clone();
        hits = hits.child(
            el().key(format!("effort-stop-{i}"))
                .role("button")
                .label(format!("Effort {lbl}"))
                .w(seg_w)
                .h(THUMB_D)
                .on_press(move |s: &mut ShellState| {
                    if let Some((provider, _, _, descriptor)) =
                        crate::selected_model_runtime_context(s)
                    {
                        crate::commit_model_options_patch(
                            s,
                            vec![(
                                crate::model_options::primary_effort_key(&provider, descriptor),
                                Some(serde_json::Value::String(value.clone())),
                            )],
                        );
                    }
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
    let levels = current_effort_levels(s);
    let runtime_effort = current_runtime_effort(s);
    let stored_effort = crate::model_options::current_effort(s);
    let active = crate::model_traits::selected_effort_index(
        &levels,
        stored_effort.as_deref().or(runtime_effort.as_deref()),
    );
    let default_index = crate::model_traits::default_effort_index(&levels);
    let label = levels
        .get(active)
        .map(|level| level.label.as_str())
        .unwrap_or("Effort");
    let supports_fast_mode = current_supports_fast_mode(s);
    let fast_enabled = crate::model_options::current_fast_mode_enabled(s);
    let can_reset = active != default_index || fast_enabled;
    let fast_control = if supports_fast_mode {
        crate::motion::interactive_button(
            el().key("effort-fast-mode")
                .role("button")
                .label(if fast_enabled {
                    "Disable fast mode"
                } else {
                    "Enable fast mode"
                })
                .size(24.0, 24.0)
                .radius(8.0)
                .center()
                .fill(if fast_enabled {
                    t.chip_fill
                } else {
                    Color::TRANSPARENT
                })
                .child(rune::icon(ICON_ZAP, 14.0).color(if fast_enabled {
                    t.accent_orange
                } else {
                    t.muted_foreground.alpha(0.75)
                })),
            t.button_secondary_hover,
        )
        .on_press(|s: &mut ShellState| {
            let next = !crate::model_options::current_fast_mode_enabled(s);
            crate::commit_model_options_patch(
                s,
                vec![(
                    "fastMode".to_string(),
                    Some(serde_json::Value::Bool(next)),
                )],
            );
        })
    } else {
        el().key("effort-fast-spacer").size(24.0, 24.0)
    };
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
                .child(fast_control)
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
                    .on_press({
                        let default_value = levels
                            .get(default_index)
                            .map(|level| level.value.clone());
                        move |s: &mut ShellState| {
                            let mut patch = Vec::new();
                            if let Some((provider, _, _, descriptor)) =
                                crate::selected_model_runtime_context(s)
                            {
                                if let Some(value) = default_value.clone() {
                                    patch.push((
                                        crate::model_options::primary_effort_key(
                                            &provider,
                                            descriptor,
                                        ),
                                        Some(serde_json::Value::String(value)),
                                    ));
                                }
                            }
                            if crate::model_options::current_fast_mode_enabled(s) {
                                patch.push((
                                    "fastMode".to_string(),
                                    Some(serde_json::Value::Bool(false)),
                                ));
                            }
                            if !patch.is_empty() {
                                crate::commit_model_options_patch(s, patch);
                            }
                        }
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
