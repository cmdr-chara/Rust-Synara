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
    body: r##"<path fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round" d="M19.7978 8.75H13.75C13.4739 8.75 13.25 8.52614 13.25 8.25V2.3557C13.25 1.86505 12.6169 1.66792 12.3384 2.07183L3.7906 14.4661C3.56185 14.7978 3.79928 15.25 4.2022 15.25H10.25C10.5261 15.25 10.75 15.4739 10.75 15.75V21.6443C10.75 22.135 11.383 22.3321 11.6616 21.9282L20.2094 9.53387C20.4382 9.20218 20.2007 8.75 19.7978 8.75Z" />"##,
};

pub(crate) static ICON_ZAP_FILLED: &rune::Icon = &rune::Icon {
    name: "zap-filled",
    view: 24.0,
    body: r##"<path fill="currentColor" d="M13.9992 2.35561C13.9992 1.12899 12.4165 0.636187 11.7202 1.64595L3.17236 14.0403C2.60048 14.8695 3.19407 15.9999 4.20137 15.9999H9.99917V21.6442C9.99917 22.8708 11.5818 23.3637 12.2782 22.3539L20.826 9.95958C21.3979 9.13036 20.8043 7.99992 19.797 7.99992H13.9992V2.35561Z" />"##,
};

pub(crate) fn ultrafast_glyph(key: &str, color: Color) -> El {
    el().key(key.to_string())
        .size(18.0, 16.0)
        .child(
            el().key(format!("{key}-echo"))
                .pin(Some(4.0), Some(1.0), None, None)
                .child(rune::icon(ICON_ZAP_FILLED, 14.0).color(color.alpha(0.55))),
        )
        .child(
            el().key(format!("{key}-front"))
                .pin(Some(0.0), Some(1.0), None, None)
                .child(rune::icon(ICON_ZAP_FILLED, 14.0).color(color)),
        )
}

pub(crate) static ICON_CHECK: &rune::Icon = &rune::Icon {
    name: "check",
    view: 24.0,
    body: r##"<path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M5.252 12.7 10.2 18.63 18.748 5.37" />"##,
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

pub(crate) fn freeze_model_chip_label(s: &mut ShellState) {
    if s.model_chip_frozen_label.is_some() || !composer_uses_effort_slider(s) {
        return;
    }
    let summary = crate::composer::composer_model_chip_summary(s);
    s.model_chip_frozen_label = Some(crate::state::FrozenModelChipLabel {
        model_label: summary.model_label,
        status_label: summary.status_label,
        context_window_label: summary.context_window_label,
        shows_fast_badge: summary.shows_fast_badge,
        shows_ultrafast_badge: summary.shows_ultrafast_badge,
    });
}

pub(crate) fn close_picker(s: &mut ShellState) {
    s.picker_open = false;
    s.picker_traits_only = false;
    s.picker_trait_menu.clear();
    s.model_chip_frozen_label = None;
}

pub fn prepare_open(s: &mut ShellState) {
    s.picker_traits_only = false;
    freeze_model_chip_label(s);
    s.picker_tabs_scroll_x.snap(0.0);
    s.picker_trait_menu.clear();
    s.effort_wheel_accumulated_px = 0.0;
    s.effort_wheel_last_at = None;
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
    if let Some((provider, instance_id, _, _)) = crate::selected_model_runtime_context(s) {
        crate::bridge::queue_provider_agents_fetch(s, &provider, &instance_id);
    }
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
    } else if let Some(thinking) = preset.thinking {
        parts.push(format!("Thinking {}", if thinking { "On" } else { "Off" }));
    }
    if preset.service_tier.as_deref() == Some("ultrafast") {
        parts.push("Ultrafast".to_string());
    } else if preset.fast_mode == Some(true) {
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
    if s.surface == "synbot" && crate::mates::pick(s, row) {
        close_picker(s);
        return;
    }
    if s.hub_form.open {
        s.hub_form.model = Some(row.clone());
        close_picker(s);
        return;
    }
    crate::commit_model_selection_for_instance(
        s,
        &row.provider,
        &row.instance_id,
        &row.slug,
        &row.display,
    );
    crate::bridge::queue_provider_agents_fetch(s, &row.provider, &row.instance_id);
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
            if row.provider == "codex" && preset.service_tier.as_deref() == Some("ultrafast") {
                if crate::model_traits::supports_ultrafast_mode(&row.provider, descriptor) {
                    patch.push((
                        "serviceTier".to_string(),
                        Some(serde_json::Value::String("ultrafast".to_string())),
                    ));
                } else {
                    patch.push(("fastMode".to_string(), Some(serde_json::Value::Bool(false))));
                }
            } else if let Some(fast_mode) = preset.fast_mode {
                if crate::model_traits::supports_fast_control(
                    &row.provider,
                    &row.slug,
                    descriptor,
                ) || (!fast_mode
                    && crate::model_traits::supports_ultrafast_mode(&row.provider, descriptor))
                {
                    patch.push((
                        "fastMode".to_string(),
                        Some(serde_json::Value::Bool(fast_mode)),
                    ));
                }
            }
            if let Some(thinking) = preset.thinking {
                if crate::model_traits::supports_thinking_control(
                    &row.provider,
                    &row.slug,
                    descriptor,
                ) {
                    patch.push((
                        "thinking".to_string(),
                        Some(serde_json::Value::Bool(thinking)),
                    ));
                }
            }
            if !patch.is_empty() {
                crate::commit_model_options_patch(s, patch);
            }
        }
    }
    close_picker(s);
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
                .font(type_::body())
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
                            .font(type_::ui_sm())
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
                close_picker(s);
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
    let current_fast_enabled = (current_supports_fast_control(s)
        || crate::model_options::current_ultrafast_supported(s))
        .then(|| crate::model_options::effective_fast_mode_enabled(s));
    let current_service_tier = crate::model_options::current_ultrafast_enabled(s)
        .then(|| "ultrafast".to_string());
    let current_thinking = crate::model_options::current_thinking_enabled(s);
    let current_provider = crate::selected_model_runtime_context(s)
        .map(|(provider, _, _, _)| provider);
    for (row_index, picker_row) in visible_models(s).into_iter().enumerate() {
        let idx = row_index + 1;
        let slug = picker_row.slug.clone();
        let name = picker_row.display.clone();
        let selected = if s.surface == "synbot" {
            s.mates.picker_matches(&picker_row)
        } else if let Some(model) = &s.hub_form.model {
            model.instance_id == picker_row.instance_id && model.slug == picker_row.slug
        } else if picker_row.preset_index.is_some() {
            s.model_slug == picker_row.slug
                && current_provider.as_deref() == Some(picker_row.provider.as_str())
                && (s.sticky_active_instance_id.is_empty()
                    || picker_row.instance_id == s.sticky_active_instance_id)
                && picker_row
                    .preset_index
                    .and_then(|index| s.starred.get(index))
                    .map(|preset| {
                        (preset.effort.is_none() || preset.effort.as_deref() == current_effort)
                            && (!(preset.service_tier.is_some() || preset.fast_mode.is_some())
                                || (preset.service_tier == current_service_tier
                                    && preset.fast_mode == current_fast_enabled))
                            && (preset.thinking.is_none() || preset.thinking == current_thinking)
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
                        .font(type_::body())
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
                            .font(type_::ui_xs())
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

fn current_supports_fast_control(s: &ShellState) -> bool {
    crate::selected_model_runtime_context(s)
        .map(|(provider, _, slug, descriptor)| {
            crate::model_traits::supports_fast_control(&provider, &slug, descriptor)
        })
        .unwrap_or(false)
}

fn current_supports_ultrafast_mode(s: &ShellState) -> bool {
    crate::selected_model_runtime_context(s)
        .map(|(provider, _, _, descriptor)| {
            crate::model_traits::supports_ultrafast_mode(&provider, descriptor)
        })
        .unwrap_or(false)
}

fn current_supports_thinking_control(s: &ShellState) -> bool {
    crate::selected_model_runtime_context(s)
        .map(|(provider, _, slug, descriptor)| {
            crate::model_traits::supports_thinking_control(&provider, &slug, descriptor)
        })
        .unwrap_or(false)
}

fn default_agent_for_provider(provider: &str) -> Option<&'static str> {
    (provider == "opencode").then_some("build")
}

fn current_agent_options(s: &ShellState) -> Vec<crate::state::ProviderAgentOption> {
    let Some((provider, instance_id, _, _)) = crate::selected_model_runtime_context(s) else {
        return Vec::new();
    };
    if provider != "opencode" {
        return Vec::new();
    }
    let cwd = crate::bridge::provider_discovery_cwd(s).unwrap_or_default();
    s.provider_agents
        .get(&(provider, instance_id, cwd))
        .cloned()
        .unwrap_or_default()
}

pub(crate) fn selected_agent_value(s: &ShellState) -> Option<String> {
    let (provider, _, _, _) = crate::selected_model_runtime_context(s)?;
    let default_agent = default_agent_for_provider(&provider)?;
    let stored = crate::model_options::option_string(crate::model_options::current_model_options(s), "agent");
    Some(stored.unwrap_or(default_agent).to_string())
}

pub(crate) fn has_agent_trait_control(s: &ShellState) -> bool {
    crate::selected_model_runtime_context(s)
        .is_some_and(|(provider, _, _, _)| default_agent_for_provider(&provider).is_some())
        && !current_agent_options(s).is_empty()
}

fn agent_display_label(s: &ShellState, value: &str) -> String {
    current_agent_options(s)
        .iter()
        .find(|agent| agent.name == value)
        .map(|agent| agent.display_name.clone())
        .unwrap_or_else(|| value.to_string())
}

fn composer_effort_slider_enabled(s: &ShellState) -> bool {
    s.settings_toggles
        .get("chats-effort-slider")
        .copied()
        .unwrap_or(true)
}

pub(crate) fn composer_uses_effort_slider(s: &ShellState) -> bool {
    composer_effort_slider_enabled(s) && !current_effort_levels(s).is_empty()
}

fn trait_row(
    s: &ShellState,
    t: &Synara,
    id: &'static str,
    label: &str,
    value_label: String,
    disabled: bool,
) -> El {
    let open = s.picker_trait_menu == id;
    let foreground = if disabled { t.muted_foreground.alpha(0.62) } else { t.foreground };
    crate::motion::interactive_row(
        row().key(format!("trait-row-{id}"))
            .role("button")
            .label(format!("{label}: {value_label}"))
            .w_full()
            .h(ROW_H)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(8.0)
            .fill(if open { t.button_secondary_hover } else { Color::TRANSPARENT })
            .child(
                el().key(format!("trait-label-{id}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        text(label.to_string())
                            .font(type_::body())
                            .color(foreground)
                            .truncate(),
                    ),
            )
            .child(
                el().key(format!("trait-value-{id}"))
                    .shrink()
                    .max_w(128.0)
                    .child(
                        text(value_label)
                            .font(type_::body())
                            .color(t.muted_foreground)
                            .truncate(),
                    ),
            )
            .child(
                rune::icon(&crate::central_icons::CI_CHEVRON_RIGHT_SMALL, 14.0)
                    .color(t.muted_foreground.alpha(0.75)),
            ),
        t.button_secondary_hover,
    )
    .on_press(move |s: &mut ShellState| {
        if disabled {
            return;
        }
        s.picker_trait_menu = if s.picker_trait_menu == id { String::new() } else { id.to_string() };
    })
}

pub(crate) fn composer_fast_mode_notice(s: &ShellState) -> Option<crate::state::FastModeNotice> {
    let is_claude = crate::selected_model_runtime_context(s)
        .is_some_and(|(provider, _, _, _)| provider == "claudeAgent");
    if !is_claude
        || !current_supports_fast_control(s)
        || !crate::model_options::effective_fast_mode_enabled(s)
        || s.selected_thread.as_deref() != Some(s.fast_mode_notice_thread_id.as_str())
    {
        return None;
    }
    s.fast_mode_notice.clone()
}

fn trait_rows(s: &ShellState, t: &Synara) -> El {
    let mut rows = col().key("picker-trait-rows").w_full().px(4.0).pb(4.0).gap(1.0);
    if current_supports_thinking_control(s) {
        let enabled = crate::model_options::current_thinking_enabled(s).unwrap_or(true);
        rows = rows.child(trait_row(
            s,
            t,
            "thinking",
            "Thinking",
            if enabled { "On" } else { "Off" }.to_string(),
            false,
        ));
    }
    if let Some((trait_, value)) = crate::model_options::current_context_window_selection(s) {
        if trait_.options.len() > 1 {
            let value_label = trait_
                .options
                .iter()
                .find(|choice| choice.value == value)
                .map(|choice| choice.label.clone())
                .unwrap_or(value);
            rows = rows.child(trait_row(s, t, "context", &trait_.label, value_label, false));
        }
    }
    let uses_slider = composer_uses_effort_slider(s);
    let levels = current_effort_levels(s);
    if !levels.is_empty() && !uses_slider {
        let stored_effort = crate::model_options::current_effort(s);
        let runtime_effort = current_runtime_effort(s);
        let prompt_controlled = ultrathink_prompt_controlled(s);
        let active = if prompt_controlled {
            levels
                .iter()
                .position(|level| level.control == crate::model_metadata::StaticEffortControl::PromptPrefix)
                .unwrap_or_else(|| {
                    crate::model_traits::selected_effort_index(
                        &levels,
                        stored_effort.as_deref().or(runtime_effort.as_deref()),
                    )
                })
        } else {
            crate::model_traits::selected_effort_index(
                &levels,
                stored_effort.as_deref().or(runtime_effort.as_deref()),
            )
        };
        let label = levels
            .get(active)
            .map(|level| level.label.clone())
            .unwrap_or_else(|| "Effort".to_string());
        let row_label = if crate::selected_model_runtime_context(s)
            .is_some_and(|(provider, _, _, _)| provider == "opencode")
        {
            "Variant"
        } else {
            "Effort"
        };
        rows = rows.child(trait_row(s, t, "effort", row_label, label, prompt_controlled));
    }
    if !uses_slider && current_supports_ultrafast_mode(s) {
        let value_label = if crate::model_options::current_ultrafast_enabled(s) {
            "Ultrafast"
        } else if crate::model_options::effective_fast_mode_enabled(s) {
            "Fast"
        } else {
            "Standard"
        };
        rows = rows.child(trait_row(s, t, "speed", "Speed", value_label.to_string(), false));
    } else if !uses_slider && current_supports_fast_control(s) {
        let notice = composer_fast_mode_notice(s);
        let value_label = if crate::model_options::effective_fast_mode_enabled(s) {
            notice
                .as_ref()
                .map(|notice| notice.label.clone())
                .unwrap_or_else(|| "Fast".to_string())
        } else {
            "Standard".to_string()
        };
        rows = rows.child(trait_row(s, t, "speed", "Speed", value_label, false));
    }
    if has_agent_trait_control(s) {
        let selected = selected_agent_value(s).unwrap_or_else(|| "build".to_string());
        let value_label = agent_display_label(s, &selected);
        rows = rows.child(trait_row(s, t, "agent", "Agent", value_label, false));
    }
    rows
}

pub(crate) fn has_trait_footer(s: &ShellState) -> bool {
    if s.hub_form.open || s.surface == "synbot" {
        return false;
    }
    !current_effort_levels(s).is_empty()
        || current_supports_thinking_control(s)
        || crate::model_options::current_context_window_selection(s)
            .is_some_and(|(trait_, _)| trait_.options.len() > 1)
        || current_supports_fast_control(s)
        || current_supports_ultrafast_mode(s)
        || has_agent_trait_control(s)
}

fn contains_ultrathink_word(text: &str) -> bool {
    // JavaScript's `\bultrathink\b` uses ASCII word characters for its
    // boundaries; underscores and non-ASCII letters do not split the match.
    fn ascii_word(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }
    let bytes = text.as_bytes();
    let needle = b"ultrathink";
    if bytes.len() < needle.len() {
        return false;
    }
    (0..=bytes.len() - needle.len()).any(|start| {
        bytes[start..start + needle.len()].eq_ignore_ascii_case(needle)
            && (start == 0 || !ascii_word(bytes[start - 1]))
            && (start + needle.len() == bytes.len() || !ascii_word(bytes[start + needle.len()]))
    })
}

pub(crate) fn ultrathink_prompt_controlled(s: &ShellState) -> bool {
    let Some((provider, _, slug, descriptor)) = crate::selected_model_runtime_context(s) else {
        return false;
    };
    provider == "claudeAgent"
        && crate::model_traits::effort_levels_for_model(&provider, &slug, descriptor)
            .iter()
            .any(|level| level.control == crate::model_metadata::StaticEffortControl::PromptPrefix)
        && contains_ultrathink_word(if crate::design_canvas::chrome::chat_active(s) {
            &s.canvas.prompt.text
        } else {
            &s.prompt.text
        })
}

fn apply_ultrathink_prompt_prefix(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with("Ultrathink:") {
        return trimmed.to_string();
    }
    if trimmed.is_empty() {
        "Ultrathink:\n".to_string()
    } else {
        format!("Ultrathink:\n{trimmed}")
    }
}

fn commit_effort_value(s: &mut ShellState, value: &str) -> bool {
    if ultrathink_prompt_controlled(s) {
        return false;
    }
    let levels = current_effort_levels(s);
    let Some(level) = levels.iter().find(|level| level.value == value) else {
        return false;
    };
    let Some((provider, _, _, descriptor)) = crate::selected_model_runtime_context(s) else {
        return false;
    };
    if provider == "claudeAgent"
        && level.control == crate::model_metadata::StaticEffortControl::PromptPrefix
    {
        let prompt = if crate::design_canvas::chrome::chat_active(s) {
            &mut s.canvas.prompt
        } else {
            &mut s.prompt
        };
        *prompt = rune::TextEdit::new(apply_ultrathink_prompt_prefix(&prompt.text));
        return true;
    }
    crate::commit_model_options_patch(
        s,
        vec![(
            crate::model_options::primary_effort_key(&provider, descriptor),
            Some(serde_json::Value::String(value.to_string())),
        )],
    )
}

fn effort_ladder_index(s: &ShellState, levels: &[crate::model_traits::ModelEffortLevel]) -> usize {
    let runtime_effort = current_runtime_effort(s);
    let stored_effort = crate::model_options::current_effort(s);
    if ultrathink_prompt_controlled(s) {
        levels
            .iter()
            .position(|level| level.control == crate::model_metadata::StaticEffortControl::PromptPrefix)
            .unwrap_or_else(|| {
                crate::model_traits::selected_effort_index(
                    levels,
                    stored_effort.as_deref().or(runtime_effort.as_deref()),
                )
            })
    } else {
        crate::model_traits::selected_effort_index(
            levels,
            stored_effort.as_deref().or(runtime_effort.as_deref()),
        )
    }
}

fn commit_effort_ladder_index(s: &mut ShellState, index: usize) -> bool {
    if ultrathink_prompt_controlled(s) {
        return false;
    }
    let levels = current_effort_levels(s);
    let Some(level) = levels.get(index) else {
        return false;
    };
    let value = level.value.clone();
    commit_effort_value(s, &value)
}

pub(crate) fn cycle_effort(s: &mut ShellState) -> bool {
    if ultrathink_prompt_controlled(s) {
        return false;
    }
    let mut levels = current_effort_levels(s);
    levels.retain(|level| level.control != crate::model_metadata::StaticEffortControl::PromptPrefix);
    if levels.len() < 2 {
        return false;
    }
    let next = (effort_ladder_index(s, &levels) + 1) % levels.len();
    commit_effort_value(s, &levels[next].value)
}

fn step_effort_ladder(s: &mut ShellState, direction: isize) {
    if ultrathink_prompt_controlled(s) {
        return;
    }
    let levels = current_effort_levels(s);
    if levels.is_empty() {
        return;
    }
    let active = effort_ladder_index(s, &levels) as isize;
    let next = (active + direction).clamp(0, levels.len() as isize - 1) as usize;
    if next as isize != active {
        commit_effort_ladder_index(s, next);
    }
}

fn canonical_effort_rank(value: &str) -> Option<usize> {
    [
        "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
    ]
    .iter()
    .position(|candidate| *candidate == value)
}

/// Strict low-to-high effort ladder shown as compact bars next to the model
/// trigger. Prompt-injected levels and Claude modes remain picker-only, and
/// non-reasoning selects such as OpenCode `variant` have no inherent order.
pub(crate) fn ordered_effort_ladder(
    s: &ShellState,
) -> Option<(Vec<crate::model_traits::ModelEffortLevel>, usize)> {
    if ultrathink_prompt_controlled(s) {
        return None;
    }
    let (provider, _, _, descriptor) = crate::selected_model_runtime_context(s)?;
    let key = crate::model_options::primary_effort_key(&provider, descriptor);
    if !matches!(key.as_str(), "reasoningEffort" | "effort" | "thinkingLevel") {
        return None;
    }
    let all_levels = current_effort_levels(s);
    let levels = all_levels
        .iter()
        .filter(|level| {
            level.control != crate::model_metadata::StaticEffortControl::PromptPrefix
                && level.value != "ultracode"
        })
        .cloned()
        .collect::<Vec<_>>();
    if levels.len() < 2 {
        return None;
    }
    let mut previous_rank = None;
    for level in &levels {
        let rank = canonical_effort_rank(&level.value)?;
        if previous_rank.is_some_and(|previous| rank <= previous) {
            return None;
        }
        previous_rank = Some(rank);
    }

    let runtime_effort = current_runtime_effort(s);
    let stored_effort = crate::model_options::current_effort(s);
    let selected = stored_effort.or(runtime_effort);
    let index = match selected.as_deref() {
        Some(value)
            if all_levels.iter().any(|level| {
                level.value == value
                    && level.control == crate::model_metadata::StaticEffortControl::PromptPrefix
            }) =>
        {
            crate::model_traits::default_effort_index(&levels)
        }
        Some(value) => levels.iter().position(|level| level.value == value)?,
        None => crate::model_traits::default_effort_index(&levels),
    };
    Some((levels, index))
}

pub(crate) fn commit_ordered_effort_ladder_index(s: &mut ShellState, index: usize) -> bool {
    let Some((levels, active)) = ordered_effort_ladder(s) else {
        return false;
    };
    if index == active {
        return false;
    }
    let Some(level) = levels.get(index) else {
        return false;
    };
    let value = level.value.clone();
    commit_effort_value(s, &value)
}

fn step_ordered_effort_ladder(s: &mut ShellState, direction: isize) {
    let Some((levels, active)) = ordered_effort_ladder(s) else {
        return;
    };
    let next = (active as isize + direction).clamp(0, levels.len() as isize - 1) as usize;
    if next != active {
        commit_ordered_effort_ladder_index(s, next);
    }
}

fn effort_wheel_inner(s: &mut ShellState, wheel: rune::WheelEvent, ordered_only: bool) -> bool {
    const STEP_PX: f32 = 40.0;
    if wheel.mods.ctrl || wheel.dy == 0.0 {
        return false;
    }
    // The control captures wheel input even while Ultrathink owns the ladder,
    // matching the upstream non-passive listener.
    if ultrathink_prompt_controlled(s) {
        return true;
    }
    let now = std::time::Instant::now();
    let fresh_gesture = wheel.phase == rune::GesturePhase::Began
        || s.effort_wheel_last_at
            .is_none_or(|last| now.duration_since(last) > std::time::Duration::from_millis(250));
    if fresh_gesture
        || (s.effort_wheel_accumulated_px != 0.0
            && s.effort_wheel_accumulated_px.signum() != wheel.dy.signum())
    {
        s.effort_wheel_accumulated_px = 0.0;
    }
    s.effort_wheel_accumulated_px += wheel.dy;
    s.effort_wheel_last_at = Some(now);
    if s.effort_wheel_accumulated_px.abs() < STEP_PX {
        return true;
    }
    // Rune's positive vertical delta is the wheel-up/content-down direction;
    // upstream maps wheel-up to one more-effort step.
    let direction = if s.effort_wheel_accumulated_px > 0.0 { 1 } else { -1 };
    s.effort_wheel_accumulated_px = 0.0;
    if ordered_only {
        step_ordered_effort_ladder(s, direction);
    } else {
        step_effort_ladder(s, direction);
    }
    true
}

fn effort_wheel(s: &mut ShellState, wheel: rune::WheelEvent) -> bool {
    effort_wheel_inner(s, wheel, false)
}

pub(crate) fn ordered_effort_wheel(s: &mut ShellState, wheel: rune::WheelEvent) -> bool {
    effort_wheel_inner(s, wheel, true)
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
    let prompt_controlled = ultrathink_prompt_controlled(s);
    let active = if prompt_controlled {
        levels
            .iter()
            .position(|level| level.control == crate::model_metadata::StaticEffortControl::PromptPrefix)
            .unwrap_or_else(|| {
                crate::model_traits::selected_effort_index(
                    &levels,
                    stored_effort.as_deref().or(runtime_effort.as_deref()),
                )
            })
    } else {
        crate::model_traits::selected_effort_index(
            &levels,
            stored_effort.as_deref().or(runtime_effort.as_deref()),
        )
    };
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
            // Hit zones are pointer implementation details; upstream exposes one
            // slider thumb to assistive technology, not one button per stop.
            el().key(format!("effort-stop-{i}"))
                .role("button")
                .label(format!("Effort {lbl}"))
                .a11y_hidden()
                .w(seg_w)
                .h(THUMB_D)
                .on_press(move |s: &mut ShellState| {
                    commit_effort_value(s, &value);
                }),
        );
    }

    let thumb_border = if s.ui_dark_theme() {
        Color::BLACK.alpha(0.35)
    } else {
        Color::BLACK.alpha(0.14)
    };
    let accent = t.accent_orange;
    let focus_base = if s.ui_dark_theme() {
        // Upstream dark focus borders mix the accent 30% toward white before
        // applying the slider's 40% ring alpha.
        Color {
            r: accent.r * 0.7 + 0.3,
            g: accent.g * 0.7 + 0.3,
            b: accent.b * 0.7 + 0.3,
            a: 1.0,
        }
    } else {
        accent
    };
    let thumb = el()
        .key("effort-thumb")
        .pin(Some(thumb_x), Some(0.0), None, None)
        .size(THUMB_D, THUMB_D)
        .radius(THUMB_D * 0.5)
        .fill(Color::WHITE)
        .border(1.0, thumb_border)
        .shadow(1.5, 4.0, Color::BLACK.alpha(0.22))
        .focus_ring_for("effort-slider", 2.0, 1.0, focus_base.alpha(0.4));

    let active_value_text = levels[active].label.clone();
    let last_index = steps.saturating_sub(1) as f64;
    let mut track_stack = el()
        .key("effort-slider")
        .label("Reasoning effort")
        .range_value(active as f64, 0.0, last_index)
        .range_step(1.0)
        .a11y_value(active_value_text)
        .disabled(prompt_controlled)
        .on_step(|s: &mut ShellState, delta, _tx| {
            step_effort_ladder(s, delta as isize);
        })
        .on_step_limit(|s: &mut ShellState, max, _tx| {
            let levels = current_effort_levels(s);
            if levels.is_empty() {
                return;
            }
            let index = if max { levels.len() - 1 } else { 0 };
            commit_effort_ladder_index(s, index);
        })
        .on_set_value(|s: &mut ShellState, value, _tx| {
            let levels = current_effort_levels(s);
            if levels.is_empty() {
                return;
            }
            let index = value.round().clamp(0.0, levels.len() as f64 - 1.0) as usize;
            commit_effort_ladder_index(s, index);
        })
        .w(TRACK_W)
        .h(THUMB_D)
        .no_focus_ring()
        .on_wheel(|s: &mut ShellState, wheel, _tx| effort_wheel(s, wheel))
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
    let prompt_controlled = ultrathink_prompt_controlled(s);
    let active = if prompt_controlled {
        levels
            .iter()
            .position(|level| level.control == crate::model_metadata::StaticEffortControl::PromptPrefix)
            .unwrap_or_else(|| {
                crate::model_traits::selected_effort_index(
                    &levels,
                    stored_effort.as_deref().or(runtime_effort.as_deref()),
                )
            })
    } else {
        crate::model_traits::selected_effort_index(
            &levels,
            stored_effort.as_deref().or(runtime_effort.as_deref()),
        )
    };
    let default_index = crate::model_traits::default_effort_index(&levels);
    let label = levels
        .get(active)
        .map(|level| level.label.as_str())
        .unwrap_or("Effort");
    let supports_fast_mode = current_supports_fast_control(s);
    let supports_ultrafast = current_supports_ultrafast_mode(s);
    let fast_enabled = crate::model_options::effective_fast_mode_enabled(s);
    let ultrafast_enabled = crate::model_options::current_ultrafast_enabled(s);
    let speed_enabled = fast_enabled || ultrafast_enabled;
    let can_reset = (!prompt_controlled && active != default_index) || speed_enabled;
    let fast_mode_notice = composer_fast_mode_notice(s);
    let speed_serving = speed_enabled && fast_mode_notice.is_none();
    let speed_color = if speed_serving {
        t.accent_orange
    } else {
        t.muted_foreground
    };
    let speed_glyph: El = if ultrafast_enabled {
        ultrafast_glyph("effort-ultrafast-glyph", speed_color).into()
    } else {
        let icon = if speed_serving { ICON_ZAP_FILLED } else { ICON_ZAP };
        rune::icon(icon, 14.0).color(speed_color).into()
    };
    let fast_control = if supports_ultrafast {
        crate::motion::interactive_button(
            el().key("effort-speed-menu")
                .role("button")
                .label(if ultrafast_enabled {
                    "Speed: Ultrafast"
                } else if fast_enabled {
                    "Speed: Fast"
                } else {
                    "Speed: Standard"
                })
                .size(24.0, 24.0)
                .radius(8.0)
                .center()
                .fill(if speed_enabled {
                    t.chip_fill
                } else {
                    Color::TRANSPARENT
                })
                .child(speed_glyph),
            t.button_secondary_hover,
        )
        .on_press(|s: &mut ShellState| {
            s.picker_trait_menu = if s.picker_trait_menu == "speed" {
                String::new()
            } else {
                "speed".to_string()
            };
        })
    } else if supports_fast_mode {
        crate::motion::interactive_button(
            el().key("effort-fast-mode")
                .role("button")
                .label(if fast_enabled {
                    if let Some(notice) = &fast_mode_notice {
                        format!("Fast mode: {}", notice.label)
                    } else {
                        "Disable fast mode".to_string()
                    }
                } else {
                    "Enable fast mode".to_string()
                })
                .size(24.0, 24.0)
                .radius(8.0)
                .center()
                .fill(if fast_enabled {
                    t.chip_fill
                } else {
                    Color::TRANSPARENT
                })
                .child(speed_glyph),
            t.button_secondary_hover,
        )
        .on_press(|s: &mut ShellState| {
            let next = !crate::model_options::effective_fast_mode_enabled(s);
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
    let mut footer = col()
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
                            if !ultrathink_prompt_controlled(s) {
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
                            }
                            if crate::model_options::effective_fast_mode_enabled(s) || crate::model_options::current_ultrafast_enabled(s) {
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
        .child(chunky_effort_slider(s, t));
    if prompt_controlled {
        footer = footer.child(
            text("Remove Ultrathink from the prompt to change effort.")
                .font(type_::body())
                .color(t.muted_foreground)
                .wrap(),
        );
    }
    footer
}

pub fn picker_panel(s: &ShellState, t: &Synara, k: &Kit) -> El {
    if s.picker_traits_only {
        let body = col().key("picker-panel").w(PICKER_W).child(composer_trait_footer(s, t));
        return crate::motion::popover_motion(rune_kit::popover::raised(k, body, 12.0));
    }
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
                    text_input(&s.picker_search, type_::body())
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
        .child(if has_trait_footer(s) {
            el().key("picker-divider").w_full().h(1.0).fill(t.border)
        } else {
            el().key("picker-divider-none").w_full().h(0.0)
        })
        .child(composer_trait_footer(s, t));
    crate::motion::popover_motion(rune_kit::popover::raised(k, body, 12.0))
}

fn composer_trait_footer(s: &ShellState, t: &Synara) -> El {
    if !has_trait_footer(s) {
        return el().key("picker-trait-footer-none").w_full().h(0.0);
    }
    let uses_slider = composer_uses_effort_slider(s);
    let mut footer = col().key("picker-trait-footer").w_full();
    if uses_slider {
        footer = footer.child(effort_footer(s, t));
    }
    footer = footer.child(trait_rows(s, t));
    if let Some(notice) = composer_fast_mode_notice(s) {
        footer = footer.child(
            el().key("fast-mode-notice")
                .w_full()
                .px(12.0)
                .pt(4.0)
                .pb(6.0)
                .child(
                    text(notice.detail)
                        .font(TextStyle::new(12.0, 400.0).lh(16.5))
                        .color(t.muted_foreground)
                        .w(PICKER_W - 24.0)
                        .wrap(),
                ),
        );
    }
    footer
}


#[derive(Clone, Debug)]
pub(crate) struct TraitMenuOption {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) selected: bool,
}

fn runtime_description(s: &ShellState, key: &str) -> Option<String> {
    crate::selected_model_runtime_context(s)
        .and_then(|(_, _, _, descriptor)| descriptor)
        .and_then(|descriptor| descriptor.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn trait_menu_options(s: &ShellState, kind: &str) -> Vec<TraitMenuOption> {
    match kind {
        "thinking" => {
            let enabled = crate::model_options::current_thinking_enabled(s).unwrap_or(true);
            vec![
                TraitMenuOption {
                    value: "on".to_string(),
                    label: "On (default)".to_string(),
                    description: String::new(),
                    selected: enabled,
                },
                TraitMenuOption {
                    value: "off".to_string(),
                    label: "Off".to_string(),
                    description: String::new(),
                    selected: !enabled,
                },
            ]
        }
        "context" => {
            let Some((trait_, selected_value)) = crate::model_options::current_context_window_selection(s)
            else {
                return Vec::new();
            };
            let default = crate::model_traits::select_trait_default(&trait_);
            trait_
                .options
                .iter()
                .map(|choice| {
                    let is_default = default.as_deref() == Some(choice.value.as_str());
                    TraitMenuOption {
                        value: choice.value.clone(),
                        label: format!("{}{}", choice.label, if is_default { " (default)" } else { "" }),
                        description: String::new(),
                        selected: choice.value == selected_value,
                    }
                })
                .collect()
        }
        "effort" => {
            let levels = current_effort_levels(s);
            let stored_effort = crate::model_options::current_effort(s);
            let runtime_effort = current_runtime_effort(s);
            let prompt_controlled = ultrathink_prompt_controlled(s);
            let selected_index = if prompt_controlled {
                levels
                    .iter()
                    .position(|level| level.control == crate::model_metadata::StaticEffortControl::PromptPrefix)
                    .unwrap_or_else(|| {
                        crate::model_traits::selected_effort_index(
                            &levels,
                            stored_effort.as_deref().or(runtime_effort.as_deref()),
                        )
                    })
            } else {
                crate::model_traits::selected_effort_index(
                    &levels,
                    stored_effort.as_deref().or(runtime_effort.as_deref()),
                )
            };
            let selected = levels.get(selected_index).map(|level| level.value.as_str());
            let default = levels
                .iter()
                .find(|level| level.is_default)
                .map(|level| level.value.as_str());
            levels
                .iter()
                .map(|level| TraitMenuOption {
                    value: level.value.clone(),
                    label: format!(
                        "{}{}",
                        level.label,
                        if Some(level.value.as_str()) == default { " (default)" } else { "" }
                    ),
                    description: String::new(),
                    selected: Some(level.value.as_str()) == selected,
                })
                .collect()
        }
        "agent" => {
            let Some((provider, _, _, _)) = crate::selected_model_runtime_context(s) else {
                return Vec::new();
            };
            let Some(default_agent) = default_agent_for_provider(&provider) else {
                return Vec::new();
            };
            let selected = selected_agent_value(s).unwrap_or_else(|| default_agent.to_string());
            current_agent_options(s)
                .iter()
                .map(|agent| TraitMenuOption {
                    value: agent.name.clone(),
                    label: format!(
                        "{}{}",
                        agent.display_name,
                        if agent.name == default_agent { " (default)" } else { "" }
                    ),
                    // Model-picker trait submenus are compact upstream; agent
                    // descriptions only appear in the separate traits menu surface.
                    description: String::new(),
                    selected: agent.name == selected,
                })
                .collect()
        }
        "speed" => {
            let ultrafast = crate::model_options::current_ultrafast_enabled(s);
            let fast = !ultrafast && crate::model_options::effective_fast_mode_enabled(s);
            let standard = !ultrafast && !fast;
            let ultrafast_supported = current_supports_ultrafast_mode(s);
            let mut options = vec![TraitMenuOption {
                value: "default".to_string(),
                label: if ultrafast_supported { "Standard".to_string() } else { "Standard (default)".to_string() },
                description: if ultrafast_supported { "Default speed".to_string() } else { String::new() },
                selected: standard,
            }];
            if current_supports_fast_control(s) {
                options.push(TraitMenuOption {
                    value: "fast".to_string(),
                    label: "Fast".to_string(),
                    description: if ultrafast_supported {
                        runtime_description(s, "fastModeDescription")
                            .unwrap_or_else(|| "Faster responses, more usage".to_string())
                    } else {
                        String::new()
                    },
                    selected: fast,
                });
            }
            if ultrafast_supported {
                options.push(TraitMenuOption {
                    value: "ultrafast".to_string(),
                    label: "Ultrafast".to_string(),
                    description: runtime_description(s, "ultrafastModeDescription").unwrap_or_else(|| {
                        "The fastest available responses for latency-sensitive work.".to_string()
                    }),
                    selected: ultrafast,
                });
            }
            options
        }
        _ => Vec::new(),
    }
}

pub(crate) fn commit_trait_menu_value(s: &mut ShellState, kind: &str, value: &str) {
    if kind == "effort" {
        if commit_effort_value(s, value) {
            s.picker_trait_menu.clear();
        }
        return;
    }
    let patch = match kind {
        "thinking" => vec![(
            "thinking".to_string(),
            Some(serde_json::Value::Bool(value == "on")),
        )],
        "context" => {
            let Some((trait_, _)) = crate::model_options::current_context_window_selection(s) else {
                return;
            };
            vec![(
                trait_.id,
                Some(serde_json::Value::String(value.to_string())),
            )]
        }
        "agent" => {
            let Some((provider, _, _, _)) = crate::selected_model_runtime_context(s) else {
                return;
            };
            let Some(default_agent) = default_agent_for_provider(&provider) else {
                return;
            };
            if value.is_empty() {
                return;
            }
            vec![(
                "agent".to_string(),
                (value != default_agent).then(|| serde_json::Value::String(value.to_string())),
            )]
        }
        "speed" => {
            if value == "ultrafast" {
                vec![(
                    "serviceTier".to_string(),
                    Some(serde_json::Value::String("ultrafast".to_string())),
                )]
            } else {
                vec![(
                    "fastMode".to_string(),
                    Some(serde_json::Value::Bool(value == "fast")),
                )]
            }
        }
        _ => return,
    };
    crate::commit_model_options_patch(s, patch);
    s.picker_trait_menu.clear();
}

fn trait_key_fragment(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

pub fn trait_menu_overlay(s: &ShellState, t: &Synara, k: &Kit) -> El {
    if !s.picker_open || s.picker_trait_menu.is_empty() {
        return el().key("picker-trait-menu-none");
    }
    let kind = s.picker_trait_menu.clone();
    let options = trait_menu_options(s, &kind);
    if options.is_empty() {
        return el().key("picker-trait-menu-none");
    }
    let width = match kind.as_str() {
        "speed" if current_supports_ultrafast_mode(s) => 232.0,
        "agent" => {
            let longest = options.iter().map(|option| option.label.chars().count()).max().unwrap_or(0);
            (64.0 + longest as f32 * 7.0).clamp(136.0, 232.0)
        }
        "context" => 188.0,
        "effort" => 168.0,
        _ => 136.0,
    };
    let mut panel = crate::motion::popover_motion(
        col().key(format!("trait-menu-{kind}"))
            .w(width)
            .py(4.0)
            .px(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(t.card)
            .border(1.0, t.border),
    );
    for option in options {
        let value = option.value.clone();
        let selected = option.selected;
        let description = option.description.clone();
        let has_description = !description.is_empty();
        let label = option.label.clone();
        let option_key = trait_key_fragment(&option.value);
        let mut content = col().key(format!("trait-option-text-{kind}-{option_key}"))
            .grow(1.0)
            .min_w(0.0)
            .gap(1.0)
            .child(
                text(label.clone())
                    .font(type_::body())
                    .color(t.foreground)
                    .truncate(),
            );
        if has_description {
            content = content.child(
                text(description)
                    .font(type_::ui_sm())
                    .color(t.muted_foreground)
                    .wrap(),
            );
        }
        let mut item = row().key(format!("trait-option-{kind}-{option_key}"))
            .role("button")
            .label(label)
            .w_full()
            .px(8.0)
            .py(if has_description { 6.0 } else { 3.0 })
            .gap(8.0)
            .items_center()
            .radius(7.0)
            .hover_fill(t.button_secondary_hover)
            .child(content);
        if selected {
            item = item.child(rune::icon(ICON_CHECK, 12.0).color(t.foreground));
        } else {
            item = item.child(el().key(format!("trait-option-check-spacer-{kind}-{option_key}")).size(12.0, 12.0));
        }
        panel = panel.child(item.on_press({
            let kind = kind.clone();
            move |s: &mut ShellState| commit_trait_menu_value(s, &kind, &value)
        }));
    }
    let anchor = if kind == "speed" && composer_uses_effort_slider(s) {
        "effort-speed-menu".to_string()
    } else {
        format!("trait-row-{kind}")
    };
    let menu = rune_kit::popover::anchored(
        k,
        rune_kit::popover::raised(k, panel, 10.0),
        &anchor,
        rune_kit::Placement::RightStart,
        0.0,
    );
    el().key("picker-trait-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| {
            s.picker_trait_menu.clear();
        })
        .child(menu)
        .into()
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
        if s.surface == "synbot" { s.mates.picker_anchor() } else { "model-chip" },
        rune_kit::Placement::TopStart,
        4.0,
    )
}
