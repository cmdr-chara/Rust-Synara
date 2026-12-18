//! Native Rune declarative UI renderer for Synara Mods (`composer.band`, `dock.pane`,
//! `status.badge`) and the capability-gated Mods management tab in Plugins & Skills.

use crate::commands::{ShellCommand, send};
use crate::state::ShellState;
use crate::theme::Synara;
use rune::el::{El, col, el, row, text};
use crate::type_scale::type_;
use rune::Color;
use rune_kit::Kit;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellModCommand {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellModItem {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub builtin: bool,
    pub enabled: bool,
    pub needs_reapproval: bool,
    pub capabilities: Vec<String>,
    pub commands: Vec<ShellModCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellSlotRender {
    pub mod_id: String,
    pub mod_name: String,
    pub slot: String,
    pub root: Value,
}

pub fn default_mods() -> Vec<ShellModItem> {
    vec![
        ShellModItem {
            id: "token-weather".into(),
            name: "Token Weather".into(),
            version: "1.0.0".into(),
            description: "Live context-window forecast strip above the composer and usage sparkline in the Mods dock.".into(),
            author: "Synara Built-in".into(),
            builtin: true,
            enabled: false,
            needs_reapproval: false,
            capabilities: vec![
                "ui.composer_band".into(),
                "ui.dock_pane".into(),
                "command.slash".into(),
                "state.kv".into(),
            ],
            commands: vec![ShellModCommand {
                name: "weather".into(),
                description: "Show instant context-window forecast without starting an LLM turn.".into(),
            }],
        },
        ShellModItem {
            id: "blast-radius".into(),
            name: "Blast Radius".into(),
            version: "1.0.0".into(),
            description: "Intercepts risky shell/destructive tool calls (rm -rf, force push, reset --hard, DROP TABLE) before execution.".into(),
            author: "Synara Built-in".into(),
            builtin: true,
            enabled: false,
            needs_reapproval: false,
            capabilities: vec![
                "hook.tool_call".into(),
                "ui.dock_pane".into(),
                "ui.status_badge".into(),
                "command.slash".into(),
                "state.kv".into(),
            ],
            commands: vec![ShellModCommand {
                name: "blast".into(),
                description: "Inspect or toggle Blast Radius guard strictness (ask / strict).".into(),
            }],
        },
    ]
}

pub fn default_slots(_msg_count: usize) -> Vec<ShellSlotRender> {
    // No mods are enabled by default, so initial slots are empty and the Home
    // composer renders identically to Electron until the user enables a mod.
    Vec::new()
}

#[allow(dead_code)]
pub fn builtin_preview_slots(msg_count: usize) -> Vec<ShellSlotRender> {
    let used = (msg_count as u64).saturating_mul(650);
    let max_tok: u64 = 200_000;
    let ratio = ((used as f64) / (max_tok as f64)).clamp(0.0, 1.0);
    let pct = (ratio * 100.0).round() as u32;
    let (forecast, tone) = if pct < 45 {
        ("Clear", "ok")
    } else if pct < 70 {
        ("Partly Cloudy", "accent")
    } else if pct < 88 {
        ("Overcast", "warn")
    } else {
        ("Storm · Compact soon", "danger")
    };
    vec![
        ShellSlotRender {
            mod_id: "token-weather".into(),
            mod_name: "Token Weather".into(),
            slot: "composer.band".into(),
            root: json!({
                "kind": "row",
                "gap": 8.0,
                "children": [
                    { "kind": "badge", "label": format!("Weather · {forecast}"), "tone": tone },
                    { "kind": "progress", "ratio": ratio, "tone": tone },
                    { "kind": "text", "value": format!("{pct}% ({}k / {}k)", used / 1000, max_tok / 1000), "tone": "mono" },
                    { "kind": "spacer" },
                    { "kind": "button", "label": "Sample", "action_id": "sample", "tone": "neutral" }
                ]
            }),
        },
        ShellSlotRender {
            mod_id: "token-weather".into(),
            mod_name: "Token Weather".into(),
            slot: "dock.pane".into(),
            root: json!({
                "kind": "col",
                "gap": 8.0,
                "children": [
                    {
                        "kind": "row",
                        "gap": 8.0,
                        "children": [
                            { "kind": "text", "value": "Token Weather", "tone": "strong" },
                            { "kind": "spacer" },
                            { "kind": "badge", "label": forecast, "tone": tone }
                        ]
                    },
                    { "kind": "progress", "ratio": ratio, "tone": tone },
                    { "kind": "sparkline", "values": [0.08, 0.14, 0.22, ratio.max(0.12)], "tone": tone },
                    { "kind": "text", "value": format!("Context: {used} / {max_tok} tokens · {msg_count} messages"), "tone": "muted" },
                    {
                        "kind": "row",
                        "gap": 6.0,
                        "children": [
                            { "kind": "button", "label": "Record sample", "action_id": "sample", "tone": "accent" },
                            { "kind": "button", "label": "Reset", "action_id": "reset", "tone": "neutral" }
                        ]
                    }
                ]
            }),
        },
        ShellSlotRender {
            mod_id: "blast-radius".into(),
            mod_name: "Blast Radius".into(),
            slot: "dock.pane".into(),
            root: json!({
                "kind": "col",
                "gap": 8.0,
                "children": [
                    {
                        "kind": "row",
                        "gap": 8.0,
                        "children": [
                            { "kind": "text", "value": "Blast Radius", "tone": "strong" },
                            { "kind": "spacer" },
                            { "kind": "badge", "label": "Ask User", "tone": "ok" }
                        ]
                    },
                    { "kind": "text", "value": "5 guard rules active · 0 intercepted", "tone": "muted" },
                    { "kind": "code", "value": "No risky commands intercepted yet." },
                    {
                        "kind": "row",
                        "gap": 6.0,
                        "children": [
                            { "kind": "button", "label": "Switch to Strict", "action_id": "toggle_strict", "tone": "accent" },
                            { "kind": "button", "label": "Clear log", "action_id": "clear_hits", "tone": "neutral" }
                        ]
                    }
                ]
            }),
        },
    ]
}

fn tone_colors(tone: &str, dark: bool) -> (Color, Color) {
    match tone {
        "ok" => (
            crate::theme::c("#16a34a").alpha(if dark { 0.16 } else { 0.10 }),
            crate::theme::c(if dark { "#4ade80" } else { "#15803d" }),
        ),
        "accent" => (
            crate::theme::c("#0169cc").alpha(if dark { 0.20 } else { 0.10 }),
            crate::theme::c(if dark { "#60a5fa" } else { "#0169cc" }),
        ),
        "warn" => (
            crate::theme::c("#d97706").alpha(if dark { 0.18 } else { 0.11 }),
            crate::theme::c(if dark { "#fbbf24" } else { "#b45309" }),
        ),
        "danger" => (
            crate::theme::c("#dc2626").alpha(if dark { 0.18 } else { 0.10 }),
            crate::theme::c(if dark { "#f87171" } else { "#b91c1c" }),
        ),
        _ => (
            if dark { crate::theme::c("#ffffff0e") } else { crate::theme::c("#00000008") },
            if dark { crate::theme::c("#d4d4d8") } else { crate::theme::c("#52525b") },
        ),
    }
}

pub fn render_node(mod_id: &str, node: &Value, dark: bool, key_prefix: &str) -> El {
    let kind = node.get("kind").and_then(|v| v.as_str()).unwrap_or("text");
    let fg = if dark { crate::theme::c("#ececef") } else { crate::theme::c("#18181b") };
    let muted = if dark { crate::theme::c("#9b9ba3") } else { crate::theme::c("#71717a") };
    let border = if dark { crate::theme::c("#ffffff16") } else { crate::theme::c("#e4e4e7") };
    let code_bg = if dark { crate::theme::c("#0c0c0e") } else { crate::theme::c("#f4f4f5") };

    match kind {
        "row" => {
            let gap = node.get("gap").and_then(|v| v.as_f64()).unwrap_or(6.0) as f32;
            let mut r = row().key(key_prefix.to_string()).w_full().gap(gap).items_center();
            if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                for (i, ch) in children.iter().enumerate() {
                    r = r.child(render_node(mod_id, ch, dark, &format!("{key_prefix}-r{i}")));
                }
            }
            r.into()
        }
        "col" => {
            let gap = node.get("gap").and_then(|v| v.as_f64()).unwrap_or(6.0) as f32;
            let mut c = col().key(key_prefix.to_string()).w_full().gap(gap);
            if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                for (i, ch) in children.iter().enumerate() {
                    c = c.child(render_node(mod_id, ch, dark, &format!("{key_prefix}-c{i}")));
                }
            }
            c.into()
        }
        "spacer" => el().key(key_prefix.to_string()).grow(1.0).into(),
        "badge" => {
            let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("neutral");
            let (bg, col_fg) = tone_colors(tone, dark);
            el().key(key_prefix.to_string())
                .px(7.0)
                .py(2.0)
                .radius(9999.0)
                .fill(bg)
                .child(text(label.to_string()).font(type_::mono_caption()).color(col_fg))
                .into()
        }
        "progress" => {
            let ratio = node.get("ratio").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0) as f32;
            let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("accent");
            let (_, bar_fg) = tone_colors(tone, dark);
            let track_w = 96.0f32;
            let fill_w = (track_w * ratio).max(if ratio > 0.0 { 4.0 } else { 0.0 });
            row().key(key_prefix.to_string())
                .w(track_w)
                .h(4.0)
                .radius(2.0)
                .fill(if dark { crate::theme::c("#ffffff14") } else { crate::theme::c("#00000010") })
                .child(
                    el().key(format!("{key_prefix}-fill"))
                        .w(fill_w)
                        .h(4.0)
                        .radius(2.0)
                        .fill(bar_fg),
                )
                .into()
        }
        "sparkline" => {
            let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("accent");
            let (_, bar_fg) = tone_colors(tone, dark);
            let vals: Vec<f32> = node
                .get("values")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
                .unwrap_or_default();
            let mut r = row()
                .key(key_prefix.to_string())
                .w_full()
                .h(24.0)
                .gap(3.0)
                .items_end();
            for (i, v) in vals.iter().take(18).enumerate() {
                let bh = (v.clamp(0.08, 1.0) * 22.0).round();
                r = r.child(
                    el().key(format!("{key_prefix}-sp-{i}"))
                        .w(5.0)
                        .h(bh)
                        .radius(2.0)
                        .fill(bar_fg.alpha(0.72)),
                );
            }
            r.into()
        }
        "code" => {
            let val = node.get("value").and_then(|v| v.as_str()).unwrap_or("");
            el().key(key_prefix.to_string())
                .w_full()
                .px(9.0)
                .py(6.0)
                .radius(6.0)
                .fill(code_bg)
                .border(1.0, border)
                .child(text(val.to_string()).font(type_::mono_caption()).color(muted))
                .into()
        }
        "button" => {
            let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("Run").to_string();
            let action_id = node
                .get("action_id")
                .or_else(|| node.get("actionId"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("neutral");
            let (bg, col_fg) = tone_colors(tone, dark);
            let mid = mod_id.to_string();
            el().key(key_prefix.to_string())
                .role("button")
                .label(label.clone())
                .px(8.0)
                .py(3.0)
                .radius(6.0)
                .fill(bg)
                .border(1.0, border)
                .hover_fill(if dark { crate::theme::c("#ffffff1c") } else { crate::theme::c("#00000014") })
                .child(text(label).font(type_::mono_caption()).color(col_fg))
                .on_press(move |_s: &mut ShellState| {
                    send(ShellCommand::ModDispatchAction {
                        mod_id: mid.clone(),
                        action_id: action_id.clone(),
                        payload: json!({}),
                    });
                })
                .into()
        }
        _ => {
            let val = node.get("value").and_then(|v| v.as_str()).unwrap_or("");
            let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("normal");
            let (font, color) = match tone {
                "strong" => (rune::TextStyle::new(13.0, 600.0), fg),
                "muted" => (type_::body(), muted),
                "mono" => (type_::mono_caption(), muted),
                "accent" => (type_::body(), tone_colors("accent", dark).1),
                "warn" => (type_::body(), tone_colors("warn", dark).1),
                "danger" => (type_::body(), tone_colors("danger", dark).1),
                _ => (type_::body(), fg),
            };
            text(val.to_string()).font(font).color(color).into()
        }
    }
}

/// Renders active `composer.band` mod slots inside a single unified frosted
/// tray right above the composer card so bands share equal edges and match
/// Synara's composer surface.
pub fn render_composer_bands(s: &ShellState, t: &Synara) -> El {
    let bands: Vec<&ShellSlotRender> = s
        .mod_slots
        .iter()
        .filter(|r| r.slot == "composer.band")
        .collect();
    if bands.is_empty() {
        return el().key("mod-composer-bands-empty").w(0.0).h(0.0).into();
    }
    let tray_bg = if s.ui_dark_theme() {
        crate::theme::c("#18191b").alpha(0.90)
    } else {
        crate::theme::c("#ffffff").alpha(0.88)
    };
    let divider = if s.ui_dark_theme() {
        crate::theme::c("#ffffff12")
    } else {
        crate::theme::c("#0000000f")
    };
    let mut tray = col()
        .key("mod-composer-bands-tray")
        .w_full()
        .radius(12.0)
        .fill(tray_bg)
        .border(1.0, t.border);
    for (idx, b) in bands.iter().enumerate() {
        if idx > 0 {
            tray = tray.child(
                el().key(format!("mod-band-sep-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(divider),
            );
        }
        tray = tray.child(
            el().key(format!("mod-band-{}-{idx}", b.mod_id))
                .w_full()
                .px(12.0)
                .py(6.0)
                .child(render_node(
                    &b.mod_id,
                    &b.root,
                    s.ui_dark_theme(),
                    &format!("mod-band-node-{}-{idx}", b.mod_id),
                )),
        );
    }
    el().key("mod-composer-bands")
        .w_full()
        .pb(6.0)
        .child(tray)
        .into()
}

/// Renders the right-dock `Mods` pane showing all active `dock.pane` slots.
pub fn render_mods_dock_pane(s: &ShellState, k: &Kit) -> El {
    let panes: Vec<&ShellSlotRender> = s
        .mod_slots
        .iter()
        .filter(|r| r.slot == "dock.pane")
        .collect();
    let card_bg = if s.ui_dark_theme() {
        crate::theme::c("#18191b")
    } else {
        k.c.layer_01
    };
    let card_border = if s.ui_dark_theme() {
        crate::theme::c("#ffffff14")
    } else {
        k.c.border_base
    };

    let mut body = col()
        .key("dock-mods-pane")
        .w_full()
        .grow(1.0)
        .px(12.0)
        .py(12.0)
        .gap(10.0)
        .child(
            row().key("dock-mods-header")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    text("Synara Mods")
                        .font(rune::TextStyle::new(13.5, 600.0))
                        .color(k.c.text_base),
                )
                .child(
                    el().key("dock-mods-count")
                        .px(6.0)
                        .py(2.0)
                        .radius(9999.0)
                        .fill(k.c.layer_02)
                        .child(
                            text(format!("{} active", s.mods.iter().filter(|m| m.enabled).count()))
                                .font(type_::mono_caption())
                                .color(k.c.text_muted),
                        ),
                )
                .child(el().key("dock-mods-sp").grow(1.0))
                .child(
                    el().key("dock-mods-refresh")
                        .role("button")
                        .label("Refresh mods")
                        .px(8.0)
                        .py(3.0)
                        .radius(6.0)
                        .fill(k.c.layer_02)
                        .hover_fill(k.c.layer_03)
                        .child(text("Refresh").font(type_::mono_caption()).color(k.c.text_base))
                        .on_press(|_s: &mut ShellState| {
                            send(ShellCommand::ModsRefresh);
                        }),
                ),
        );

    if panes.is_empty() {
        body = body.child(
            col().key("dock-mods-empty")
                .w_full()
                .px(16.0)
                .py(16.0)
                .radius(10.0)
                .fill(card_bg)
                .border(1.0, card_border)
                .gap(4.0)
                .child(text("No dock panes active").font(type_::body()).color(k.c.text_base))
                .child(
                    text("Enable a mod with `ui.dock_pane` in Plugins & Skills → Mods.")
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                ),
        );
    } else {
        for (idx, p) in panes.iter().enumerate() {
            body = body.child(
                col().key(format!("dock-mod-card-{}-{idx}", p.mod_id))
                    .w_full()
                    .px(12.0)
                    .py(12.0)
                    .radius(10.0)
                    .fill(card_bg)
                    .border(1.0, card_border)
                    .child(render_node(
                        &p.mod_id,
                        &p.root,
                        s.ui_dark_theme(),
                        &format!("dock-mod-node-{}-{idx}", p.mod_id),
                    )),
            );
        }
    }

    body.into()
}

/// Renders the capability-gated **Mods** catalog inside `plugins_surface`
/// using Synara's native `plugins_surface` 2-column card layout, Codex `#0169cc`
/// tokens, and `rune_kit::Switch`.
pub fn render_mods_catalog(s: &ShellState, k: &Kit, query: &str) -> El {
    let dark = s.ui_dark_theme();
    let card_bg = crate::theme::c(if dark { "#161618" } else { "#ffffff" });
    let card_border = crate::theme::c(if dark { "#26262a" } else { "#e4e4e7" });
    let accent = crate::theme::c("#0169cc");
    let active_border = accent.alpha(0.55);

    let filtered: Vec<&ShellModItem> = s
        .mods
        .iter()
        .filter(|m| {
            query.is_empty()
                || m.name.to_ascii_lowercase().contains(query)
                || m.id.to_ascii_lowercase().contains(query)
                || m.description.to_ascii_lowercase().contains(query)
                || m.capabilities
                    .iter()
                    .any(|c| c.to_ascii_lowercase().contains(query))
        })
        .collect();

    let mut grid = col().key("mods-catalog-list").w_full().gap(10.0);
    if filtered.is_empty() {
        grid = grid.child(
            col().key("mods-catalog-empty")
                .w_full()
                .py(40.0)
                .center()
                .gap(6.0)
                .child(text("No matching mods").font(type_::body()).color(k.c.text_base))
                .child(
                    text("Drop a manifest in ~/.synara-rune/mods/<id>/mod.json and refresh.")
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                ),
        );
        return grid.into();
    }

    for pair in filtered.chunks(2) {
        let mut r = row()
            .key(format!("mods-row-{}", pair[0].id))
            .w_full()
            .gap(10.0);
        for m in pair {
            let mid = m.id.clone();
            let next_enabled = !m.enabled;
            let caps_to_approve = m.capabilities.clone();
            let mut cap_row = row()
                .key(format!("mod-caps-{}", m.id))
                .w_full()
                .min_w(0.0)
                .gap(5.0)
                .items_center();
            for cap in m.capabilities.iter().take(2) {
                cap_row = cap_row.child(
                    el().key(format!("mod-cap-{}-{cap}", m.id))
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(k.c.layer_02)
                        .child(text(cap.clone()).font(type_::mono_caption()).color(k.c.text_muted)),
                );
            }
            if m.capabilities.len() > 2 {
                cap_row = cap_row.child(
                    el().key(format!("mod-cap-more-{}", m.id))
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(k.c.layer_02)
                        .child(
                            text(format!("+{}", m.capabilities.len() - 2))
                                .font(type_::mono_caption())
                                .color(k.c.text_faint),
                        ),
                );
            }

            let cmd_summary = if m.commands.is_empty() {
                String::new()
            } else {
                let names: Vec<String> = m.commands.iter().map(|c| format!("/{}", c.name)).collect();
                names.join(" · ")
            };

            let card = col()
                .key(format!("mod-card-{}", m.id))
                .grow(1.0)
                .min_w(0.0)
                .px(14.0)
                .py(14.0)
                .gap(8.0)
                .radius(10.0)
                .fill(card_bg)
                .border(1.0, if m.enabled { active_border } else { card_border })
                .child(
                    row().key(format!("mod-head-{}", m.id))
                        .w_full()
                        .items_center()
                        .gap(8.0)
                        .child(
                            rune::icon(&rune_kit::glyphs::SPARKLE, 12.0)
                                .color(if m.enabled { accent } else { k.c.text_muted }),
                        )
                        .child(
                            text(m.name.clone())
                                .font(rune::TextStyle::new(13.5, 600.0))
                                .color(k.c.text_base),
                        )
                        .child(
                            el().key(format!("mod-ver-{}", m.id))
                                .px(6.0)
                                .py(2.0)
                                .radius(5.0)
                                .fill(k.c.layer_02)
                                .child(
                                    text(format!("v{}", m.version))
                                        .font(type_::mono_caption())
                                        .color(k.c.text_muted),
                                ),
                        )
                        .child(el().key(format!("mod-sp-{}", m.id)).grow(1.0))
                        .child(
                            row().key(format!("mod-toggle-{}", m.id))
                                .role("button")
                                .label(if m.enabled {
                                    format!("Disable {}", m.name)
                                } else {
                                    format!("Approve & Enable {}", m.name)
                                })
                                .items_center()
                                .gap(6.0)
                                .child(rune_kit::Switch::new(m.enabled).hide_label().build(k))
                                .on_press(move |s: &mut ShellState| {
                                    if let Some(item) = s.mods.iter_mut().find(|x| x.id == mid) {
                                        item.enabled = next_enabled;
                                    }
                                    if !next_enabled {
                                        s.mod_slots.retain(|slot| slot.mod_id != mid);
                                    }
                                    send(ShellCommand::ModSetEnabled {
                                        mod_id: mid.clone(),
                                        enabled: next_enabled,
                                        approved_capabilities: caps_to_approve.clone(),
                                    });
                                }),
                        ),
                )
                .child(
                    text(m.description.clone())
                        .font(type_::body())
                        .color(k.c.text_muted)
                        .wrap(),
                )
                .child(cap_row)
                .child(
                    row().key(format!("mod-foot-{}", m.id))
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(text(m.author.clone()).font(type_::mono_caption()).color(k.c.text_faint))
                        .child(el().key(format!("mod-foot-sp-{}", m.id)).grow(1.0))
                        .child(
                            text(cmd_summary)
                                .font(type_::mono_caption())
                                .color(k.c.text_muted),
                        ),
                );

            r = r.child(card);
        }
        if pair.len() == 1 {
            r = r.child(el().key(format!("mods-pad-{}", pair[0].id)).grow(1.0));
        }
        grid = grid.child(r);
    }

    grid.into()
}
