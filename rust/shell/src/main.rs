#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Synara desktop shell, rune port. Talks to the rust/app backend over the
//! native WS-RPC protocol; renders the workspace natively.

mod accounts;
mod automations;
mod claude_settings;
mod code_review;
mod feedback;
mod inbox;
mod hubs;
mod palette;
mod plugin_library;
mod general;
mod preferences;
mod project_menu;
mod provider_sign_in;
mod settings;
mod shortcut_recorder;
mod tasks;
mod terminal_workspace;
mod transcript_view;
mod window_frame;
mod workspace_dock;
mod workspace_sidebar;

use crate::accounts::{
    DEFAULT_NEW_CHAT_PROVIDER, USER_PROVIDER_KINDS, apply_default_or_available_model_selection,
    apply_sticky_model_selection, codex_account_instance_id, commit_model_options_patch,
    commit_model_selection, commit_model_selection_for_instance,
    derive_provider_account_options, load_disabled_providers,
    model_selection_instance_for_new_pick, model_selection_instance_id_for_model,
    provider_display_name, provider_enabled, remove_starred_preset,
    resolve_selected_codex_account_id, save_disabled_providers, selected_model_runtime_context,
    starred_model_is_starred, toggle_starred_model_for_instance,
};
use crate::automations::{
    automation_delete_overlay, automation_dialog_overlay, automations_surface,
};
use crate::claude_settings::claude_settings_text_poll;
use crate::code_review::{
    codereview_surface, cr_detail_menu_overlay, cr_filter_menu_overlay, cr_merge_menu_overlay,
    cr_more_menu_overlay, cr_sort_menu_overlay,
};
use crate::feedback::{close_feedback_dialog, feedback_dialog_overlay};
use crate::inbox::inbox_surface;
use crate::palette::{
    close_sidebar_palette, handle_palette_key, open_sidebar_palette,
    sidebar_palette_is_browse_query, sidebar_palette_overlay,
};
use crate::plugin_library::{
    plugin_library_preferred_provider, plugin_library_section_title, plugins_surface,
};
use crate::preferences::{
    apply_startup_appearance, apply_startup_theme, default_layout_toggles,
    restore_default_settings,
};
use crate::project_menu::{
    archive_project_confirm_overlay, cancel_project_bulk_archive, close_project_run_dialog,
    close_space_creator, normalize_workspace_root_for_comparison, project_dev_servers_poll,
    project_menu_overlay, project_run_dialog_overlay, project_run_discovery_activation_step,
    project_run_discovery_poll_at, space_creator_overlay, take_project_bulk_archive_command,
    workspace_root_within,
};
use crate::provider_sign_in::{provider_sign_in_overlay, provider_sign_in_poll};
use crate::settings::{
    custom_model_provider_menu_overlay, default_account_menu_overlay,
    is_settings_menu_accelerator, open_settings_surface, ranked_settings_search_entries,
    select_settings_search_result, settings_restore_overlay, settings_search_entry_is_visible,
    settings_surface,
};
use crate::shortcut_recorder::{
    recorder_mods_have_any, shortcut_recorder_overlay, shortcut_reset_overlay,
    submit_shortcut_recorder,
};
use crate::tasks::{kanban_project_selected, tasks_surface};
use crate::terminal_workspace::{
    close_terminal_in_workspace_state, close_terminal_workspace_view, dock_terminal,
    load_terminal_workspaces, open_terminal_workspace, open_thread_chat_page_state,
    open_thread_terminal_page_state, persist_terminal_workspaces, set_terminal_workspace_tab,
    should_prompt_for_terminal_close, start_terminal_cursor_blink,
    start_terminal_font_metric_watch, terminal_close_overlay, terminal_search_poll,
    terminal_thread_target_project, terminal_workspace_chat_tab_active, terminal_workspace_open,
    terminal_workspace_overlay, terminal_workspace_terminal_tab_active,
    toggle_terminal_workspace, workspace_surface_tabs,
};
use crate::transcript_view::transcript;
use crate::window_frame::frame_root_for_platform;
use crate::workspace_dock::{dock_panel, toggle_dock_pane};
use crate::workspace_sidebar::{
    account_popover, close_extras_menu, extras_menu_overlay, more_menu_overlay, rail,
    rename_overlay, sidebar, sidebar_surface_menu_overlay, thread_menu_overlay,
    translucent_sidebar_on, wrap_vibrant_sidebar,
};
#[cfg(test)]
use crate::accounts::{
    model_selection_instance_id_for_provider, resolve_new_chat_default_instance_id,
    selected_new_chat_account, sticky_model_selection_for_new_chat, toggle_starred_model,
};
#[cfg(test)]
use crate::palette::{SidebarPaletteTarget, activate_sidebar_palette_target_tx};
#[cfg(test)]
use crate::preferences::{
    apply_default_settings_state, insert_new_chat_default_into_object,
    insert_starred_models_into_object, insert_sticky_model_selections_into_object,
    insert_thread_model_options_into_object, read_new_chat_default_from_object,
    read_starred_models_from_object, read_sticky_model_selections_from_object,
    read_thread_model_options_from_object, settings_restore_changed_labels,
};
#[cfg(test)]
use crate::settings::{
    add_custom_model, custom_model_editor_providers, custom_model_input_mut,
    custom_model_key_fragment, display_fs_path, format_minor_price, remove_custom_model,
    setting_row_anchor_id, settings_search_entries, validate_custom_model_input,
};
#[cfg(test)]
use crate::transcript_view::phase_summary;

mod central_icons;
mod brand_icons;
mod provider_icons;
mod rail_icons;
mod logo;
mod composer;
mod cache_review;
mod interactions;
mod plans;
mod context_window;
mod model_metadata;
mod model_options;
mod model_traits;
mod design_canvas;
#[path = "../../app/src/design_canvas_code.rs"]
mod design_canvas_code;
mod canvas_library;
mod motion;
mod mods_ui;
mod picker;
mod theme;
mod type_scale;
mod tour;
mod onboarding;
mod inbox_slots;
mod hero_scene;
mod visuals;
mod commands;
mod keybindings;
mod sign_in_output;
mod terminal_emulator;
mod notifications;
mod backend;
mod bridge;
mod desktop_identity;
mod ws_client;
#[cfg(test)]
mod property_tests;

use rune::tok::space;
use crate::type_scale::type_;
use rune::{App, AppSpec, Color, Cx, El, col, el, row, TextEdit};

// CSS-like ink placement experiment: upstream positions glyph ink at the top of the
// line box plus half-leading; rune's default Relative mode centers differently and
// leaves every label a few px lower than the Electron reference. TopAligned matches.
fn text(body: impl Into<String>) -> El {
    rune::text(body.into()).line_height_mode(rune::LineHeightMode::TopAligned)
}
use rune_kit::Kit;

thread_local! {
    static RUNTIME_SYSTEM_DARK: std::cell::Cell<bool> = std::cell::Cell::new(system_dark_mode());
}

fn sync_runtime_system_dark(dark: bool) {
    RUNTIME_SYSTEM_DARK.with(|value| value.set(dark));
}

fn runtime_system_dark() -> bool {
    RUNTIME_SYSTEM_DARK.with(|value| value.get())
}

fn tour_marker_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("tour-seen")
}

pub(crate) fn mark_tour_seen() {
    let p = tour_marker_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(p, b"1");
}

fn onboarding_marker_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("onboarding-seen")
}

fn onboarding_seen() -> bool {
    onboarding_marker_path().exists()
}

pub(crate) fn mark_onboarding_seen() {
    let p = onboarding_marker_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(p, b"1");
}

fn mates_intro_marker_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("mates-intro-seen")
}

pub(crate) fn mates_intro_seen() -> bool {
    mates_intro_marker_path().exists()
}

fn mark_mates_intro_seen() {
    let p = mates_intro_marker_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(p, b"1");
}

impl state::ShellState {
    /// Resolved UI theme. `dark_theme` is the explicit/startup value; System follows the
    /// runtime OS appearance, which Rune keeps current while the window is open.
    pub(crate) fn ui_dark_theme(&self) -> bool {
        if self.theme_mode == "system" {
            runtime_system_dark()
        } else {
            self.dark_theme
        }
    }
}

mod state;
use state::ShellState;

pub(crate) fn shortcut_label_for_platform<'a>(is_macos: bool, macos: &'a str, other: &'a str) -> &'a str {
    if is_macos { macos } else { other }
}

pub(crate) fn platform_shortcut_label<'a>(macos: &'a str, other: &'a str) -> &'a str {
    shortcut_label_for_platform(cfg!(target_os = "macos"), macos, other)
}

#[cfg(test)]
mod shortcut_label_tests {
    use super::shortcut_label_for_platform;

    #[test]
    fn shortcut_labels_match_upstream_platform_conventions() {
        assert_eq!(shortcut_label_for_platform(true, "\u{2318}B", "Ctrl+B"), "\u{2318}B");
        assert_eq!(shortcut_label_for_platform(false, "\u{2318}B", "Ctrl+B"), "Ctrl+B");
        assert_eq!(shortcut_label_for_platform(false, "\u{21e7}\u{2318}M", "Ctrl+Shift+M"), "Ctrl+Shift+M");
    }
}

fn provider_glyph(provider: &str) -> &'static rune::Icon {
    use crate::provider_icons::*;
    match provider {
        "claude" | "anthropic" => PI_CLAUDE,
        "codex" | "openai" => PI_CODEX,
        "cursor" => PI_CURSOR,
        "grok" | "xai" => PI_GROK,
        "pi" | "omp" | "oh-my-pi" => PI_PI,
        "opencode" => PI_OPENCODE,
        "droid" | "factory" => PI_DROID,
        "devin" => PI_DEVIN,
        "antigravity" | "gemini" | "google" => PI_ANTIGRAVITY,
        _ => &rune_kit::glyphs::SPARKLE,
    }
}

// upstream display face: Cal Sans (embedded), used for the wordmark, panel titles
// and empty-state titles. single-weight cut — pair with normal weight per upstream note.
fn display_font(size: f32) -> rune::TextStyle {
    rune::TextStyle::new(size, 400.0).family(rune::Family::Named("Cal Sans"))
}

// Match EmptyChatBackdrop's 2px grid. The last cell extends past the
// viewport on odd dimensions, and the content card clips it.
struct HeroCache {
    dark: bool,
    style: usize,
    dims: (u32, u32),
    scale: usize,
    pixels: rune::Pixels,
}
static HERO_CACHE: std::sync::Mutex<Option<HeroCache>> = std::sync::Mutex::new(None);

fn release_hero_cache() {
    if let Ok(mut guard) = HERO_CACHE.try_lock() {
        *guard = None;
    }
}

fn hero_pixels(pane_w: f64, pane_h: f64, dark: bool, env_scale: f32, style: usize) -> rune::Pixels {
    // exact pane size: quantizing up and letting SurfaceFit::Fill resample the
    // binary dither destroys dot contrast (muddy look). recomposition only
    // happens on resize and is cached per exact dimension.
    let quant = |v: f64| -> u32 { v.max(2.0) as u32 };
    let dims = (quant(pane_w), quant(pane_h));
    let mut guard = HERO_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let px_per_cell = (env_scale as f64 * 2.0).round().max(2.0) as usize;
    if let Some(cache) = guard.as_ref() {
        if cache.dark == dark && cache.style == style && cache.dims == dims && cache.scale == px_per_cell {
            return cache.pixels.clone();
        }
    }
    let w = dims.0 as f64;
    let h = dims.1 as f64;
    // EmptyChatBackdrop measures the children of the heading and project
    // row. The latter includes a visually hidden control at the viewport
    // origin, so its quiet zone extends to the upper left of the scene.
    let hero_center = (h - 158.25) / 2.0;
    let heading_half_width = 160.18_f64.min(w / 2.0);
    let composer_left = ((w - 736.0) / 2.0).max(20.0);
    let zones = [
        hero_scene::QuietZone {
            left: w / 2.0 - heading_half_width, top: hero_center - 45.25,
            right: w / 2.0 + heading_half_width, bottom: hero_center + 45.25,
        },
        hero_scene::QuietZone {
            left: 0.0, top: 0.0, right: composer_left + 146.75, bottom: h - 123.25,
        },
    ];
    let accent = if dark { (0xf2, 0x61, 0x2d) } else { (0xc7, 0x46, 0x14) };
    let scene = if style == 1 {
        hero_scene::build_gradient_scene_themed(w, h, accent, &zones, dark, px_per_cell)
    } else {
        hero_scene::build_hero_scene_themed(w, h, accent, &zones, dark, px_per_cell)
    };
    let pixels = match guard.as_ref() {
        Some(cache) => {
            cache.pixels.replace(scene.width, scene.height, scene.rgba);
            cache.pixels.clone()
        }
        None => rune::Pixels::from_rgba(scene.width, scene.height, scene.rgba),
    };
    *guard = Some(HeroCache { dark, style, dims, scale: px_per_cell, pixels: pixels.clone() });
    pixels
}

fn hero(s: &ShellState, k: &Kit, pane_width: f32, win_h: f32, env_scale: f32) -> El {
    // upstream empty-state: full-bleed dithered temple backdrop, centered logo
    // glyph + project-aware prompt.
    // upstream: the prompt names the active workspace project — pseudo-projects
    // (kind "chat"/"group" backing threads and bots) never qualify.
    let canvas = design_canvas::chrome::active(s);
    let project = s.projects.iter()
        .find(|p| p.kind == "project" && (!canvas || Some(&p.id) == s.canvas.project_id.as_ref()))
        .map(|p| p.name.clone());
    let question = match project.as_deref() {
        Some(name) if !name.is_empty() => format!("What should we do in {name}?"),
        _ => "What should we work on?".to_string(),
    };
    let mut out = col().key("hero")
        .grow(1.0)
        .w_full();
    if s.appearance_bg_style != 2 && (canvas || !terminal_workspace_terminal_tab_active(s)) {
        let pane_height = win_h - HEADER_HEIGHT - FRAME_INSET;
        let grid_size = |px: f32| (px / 2.0).ceil() * 2.0;
        out = out.child(
            el().key("hero-backdrop")
                .pin(Some(0.0), Some(0.0), None, None)
                .size(grid_size(pane_width), grid_size(pane_height))
                .opacity(s.appearance_bg_intensity as f32 / 100.0)
                .pixels_fit(
                    &hero_pixels(
                        pane_width as f64,
                        pane_height as f64,
                        s.ui_dark_theme(),
                        env_scale,
                        s.appearance_bg_style,
                    ),
                    rune::SurfaceFit::Fill,
                ),
        );
    }
    out.child(
            // grow to fill remaining space above composer_wrap so composer.band strips
            // never push the Home composer past the bottom edge of the window.
            col().key("hero-inner")
                .grow(1.0)
                .min_h(120.0)
                .w_full()
                .center()
                .child(
                    rune::icon(&crate::logo::SYNARA_LOGO, 40.0)
                        .color(k.c.text_base),
                )
                .child(el().key("hero-gap").h(16.0))
                .child(
                    // upstream h2: text-[30px] font-normal leading-[1.15] tracking tight
                    text(question)
                        .max_w((pane_width - 40.0).max(1.0))
                        .wrap()
                        .align(rune::Align::Center)
                        .font(rune::TextStyle::new(30.0, 400.0).lh(34.5).tracking(-0.45))
                        .color(k.c.text_base),
                ),
        )
        // upstream: the dither is full-bleed — the composer floats over it.
        .child(crate::composer::composer_wrap(s, &crate::theme::of(s.ui_dark_theme())))
}

const COMPACT_WIDTH: f32 = 768.0;
const RAIL_WIDTH: f32 = 51.0;
const SIDEBAR_WIDTH: f32 = 257.0; // 16rem of content plus the outer hairline
const HEADER_HEIGHT: f32 = 44.0;
const FRAME_INSET: f32 = 3.0;

fn tab_bar(s: &ShellState, k: &Kit, caption_trailing: f32, dock_width: f32, compact: bool) -> El {
    let bar_bg = crate::theme::of(s.ui_dark_theme()).chrome;
    let vibrant = translucent_sidebar_on(s);
    // Electron desktopChrome.ts: MAC_DESKTOP_TOP_BAR_TRAFFIC_LIGHT_GUTTER_CSS_PX = 90.
    let traffic_pad = if cfg!(target_os = "macos") { 90.0 } else { 0.0 };
    let toggle_slot_w = if cfg!(target_os = "macos") {
        traffic_pad + 32.0
    } else {
        // Windows/Linux have no traffic-light gutter: upstream places the
        // toggle 16px into the fixed 51px rail instead of pinning it to the edge.
        51.0
    };
    let left_toggle = row().key("sidebar-toggle-slot")
        .pl(if cfg!(target_os = "macos") { traffic_pad } else { 16.0 })
        .w(toggle_slot_w)
        .h_full()
        .items_center()
        .child(
            el().key("sidebar-toggle")
                .role("button")
                .label("Toggle sidebar")
                .size(24.0, 24.0)
                .center()
                .radius(6.0)
                .child(rune::icon(&crate::central_icons::CI_SIDEBAR_LEFT, 16.0).color(k.c.text_muted))
                .on_press(move |s: &mut ShellState| {
                    if compact {
                        s.compact_rail_open = !s.compact_rail_open;
                    } else {
                        s.sidebar_hidden = !s.sidebar_hidden;
                    }
                }),
        );
    let mates_chat = s.surface == "synbot" && s.account_state != "signed-out";
    let sidebar_open = matches!(s.surface.as_str(), "chat" | "settings" | "automations" | "hubs" | "synbot") && !s.sidebar_hidden;
    let left_w = if sidebar_open && !compact { RAIL_WIDTH + SIDEBAR_WIDTH } else { toggle_slot_w };
    let mut left_strip = row().key("tab-bar-left")
        .w(left_w)
        .h_full()
        .items_center()
        .child(left_toggle);
    if sidebar_open {
        left_strip = left_strip
            .child(el().key("tab-sidebar-spacer").grow(1.0))
            .child(
                el().key("tab-sidebar-divider")
                    .w(1.0)
                    .h(20.0)
                    .fill(k.c.border_base),
            );
    }
    let left_el = if vibrant {
        wrap_vibrant_sidebar("tab-bar-vibrant", left_w, s.ui_dark_theme(), [0.0; 4], left_strip)
    } else {
        left_strip.fill(bar_bg)
    };
    let mut bar = row().key("tab-bar-right")
        .grow(1.0)
        .h_full()
        .pl(20.0)
        .pr(if cfg!(target_os = "windows") {
            138.0
        } else if caption_trailing > 0.0 {
            caption_trailing
        } else {
            20.0 + FRAME_INSET
        })
        .gap(8.0)
        .items_center()
        .fill(bar_bg);
    let editor = design_canvas::chrome::active(s);
    if editor {
        bar = bar.child(design_canvas::chrome::title(s, k));
    } else if s.surface == "design" {
        // upstream /canvas: the chrome row carries the palette glyph + bold title
        bar = bar.child(
            row().key("design-chrome-title")
                .gap(8.0)
                .items_center()
                .child(rune::icon(&crate::central_icons::CI_COLOR_PALETTE, 20.0).color(k.c.text_base))
                .child(text("Synara Design".to_string()).font(type_::ui_lg()).color(k.c.text_base)),
        );
    }
    if mates_chat {
        // upstream: SynBot renders as a chat tab with the bot avatar + name
        bar = bar.child(
            row().key("synbot-tab")
                .h(26.0)
                .px(8.0)
                .gap(6.0)
                .items_center()
                .radius(7.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_01)
                .child(rune::icon(&crate::central_icons::CI_ROBOT, 12.0).color(k.c.text_muted))
                .child(text("SynMate".to_string()).font(type_::body()).color(k.c.text_base)),
        );
    }
    if s.surface == "chat" { if let Some(sel) = s.selected_thread.as_deref() {
        if let Some(t) = s.threads.iter().find(|t| t.id == sel) {
            bar = bar.child(
                row().key("tab-active")
                    .h(26.0)
                    .px(8.0)
                    .gap(6.0)
                    .items_center()
                    .radius(7.0)
                    .border(1.0, k.c.border_base)
                    .fill(k.c.layer_01)
                    .child(
                        rune::icon(&rune_kit::glyphs::SPARKLE, 11.0)
                            .color(k.c.text_muted),
                    )
                    .child(
                        el().key("tab-title").shrink().child(
                            text(t.title.clone()).font(type_::body()).color(k.c.text_base).truncate(),
                        ),
                    )
                    .child(
                        el().key("tab-close")
                            .role("button")
                            .label("Close tab")
                            .size(14.0, 14.0)
                            .center()
                            .child(
                                rune::icon(&rune_theme_opencode::icons::CLOSE, 9.0).color(k.c.text_muted),
                            )
                            .on_press(|s: &mut ShellState| {
                                s.reset_draft_workspace();
                                s.selected_thread = None;
                                s.messages.clear();
                                s.composer_resume_target_available = false;
                            }),
                    ),
            );
        }
    }
    }
    if s.surface == "chat" {
    bar = bar.child(
        el().key("tab-new")
            .role("button")
            .label("New thread in this workspace")
            .size(28.0, 28.0)
            .radius(10.0)
            .hover_fill(k.c.layer_01)
            .center()
            .child(rune::icon(&central_icons::CI_PLUS, 16.0).color(k.c.text_muted))
            .on_press(|_s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::NewThread);
            }),
    );
    }
    bar = bar.child(el().key("tab-spacer").grow(1.0));
    if s.surface == "tasks" && !kanban_project_selected(s) {
        // upstream: the List/Kanban segmented control lives in the chrome row
        bar = bar.child(
            row().key("tasks-view-toggle")
                .gap(4.0)
                .items_center()
                .child(
                    el().key("tasks-view-list")
                        .role("button")
                        .label("List view")
                        .px(10.0)
                        .py(4.0)
                        .radius(6.0)
                        .fill(if s.tasks_view == "list" { k.c.text_base.alpha(0.04) } else { Color::TRANSPARENT })
                        .child(text("List".to_string()).font(type_::body()).color(if s.tasks_view == "list" { k.c.text_base } else { k.c.text_muted }))
                        .on_press(|s: &mut ShellState| {
                            s.tasks_view = "list".to_string();
                            s.kanban_project_id = None;
                        }),
                )
                .child(
                    el().key("tasks-view-kanban")
                        .role("button")
                        .label("Kanban view")
                        .px(10.0)
                        .py(4.0)
                        .radius(6.0)
                        .fill(if s.tasks_view == "kanban" { k.c.text_base.alpha(0.04) } else { Color::TRANSPARENT })
                        .child(text("Kanban".to_string()).font(type_::body()).color(if s.tasks_view == "kanban" { k.c.text_base } else { k.c.text_muted }))
                        .on_press(|s: &mut ShellState| {
                            s.tasks_view = "kanban".to_string();
                            s.kanban_project_id = None;
                        }),
                ),
        );
    }
    if mates_chat {
        // upstream: the SynBot chrome carries the model chip top-right
        // (the composer is a slim pill without one).
        bar = bar.child(
            el().key("synbot-model-chip")
                .role("button")
                .label("Change model")
                .h(24.0)
                .px(6.0)
                .center()
                .radius(6.0)
                .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
                    if s.picker_open {
                        crate::picker::close_picker(s);
                    } else {
                        s.picker_open = true;
                        crate::picker::prepare_open(s);
                        crate::picker::reveal_active_tab(s, tx);
                    }
                })
                .child(
                    row().key("synbot-model-chip-row")
                        .gap(5.0)
                        .items_center()
                        .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 13.0).color(k.c.text_muted))
                        .child(text("Adaptive".to_string()).font(type_::body()).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted)),
                ),
        );
    }
    if editor {
        bar = bar.child(design_canvas::chrome::controls(s, k, compact));
    } else if s.surface == "design" && s.canvas_library.visible {
        if s.canvas_library.section != canvas_library::Section::Archive {
            bar = bar.child(canvas_library::new_button(canvas_library::Resource::Canvas, k));
        }
    } else if s.surface == "design" && s.billing_access != "granted" && !s.canvas.unlocked_local {
        bar = bar.child(
            el().key("design-open-local")
                .role("button")
                .label("Open local canvas")
                .px(10.0)
                .h(28.0)
                .center()
                .radius(8.0)
                .hover_fill(k.c.layer_02)
                .child(text("Open local canvas").font(type_::body()).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    s.canvas.unlocked_local = true;
                    if s.canvas.active_work_id == "work-local" {
                        s.canvas.status_msg = "Preview".into();
                    }
                    crate::commands::send(crate::commands::ShellCommand::CanvasList(canvas_library::Section::Recent));
                }),
        );
    }
    if s.surface == "automations" {
        bar = bar.child(
            el().key("automations-refresh")
                .role("button")
                .label("Refresh")
                .size(28.0, 28.0)
                .center()
                .radius(10.0)
                .hover_fill(k.c.layer_01)
                .child(rune::icon(&central_icons::CI_UNDO, 16.0).color(k.c.text_muted))
                .on_press(|_: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::FetchAutomations);
                }),
        );
    }
    if s.surface == "settings" {
        bar = bar.child(
            el().key("settings-close")
                .role("button")
                .label("Close settings")
                .size(24.0, 24.0)
                .radius(8.0)
                .hover_fill(k.c.layer_01)
                .center()
                .child(text("×").font(type_::body()).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| s.surface = "chat".into()),
        );
    }
    // Keep the panel controls over the chat column when the right dock is open.
    // upstream top-right cluster: bottom & right panel toggles on chat/synbot surfaces.
    if s.surface == "chat" || mates_chat {
        let icons: [&'static rune::Icon; 2] = [
            &crate::central_icons::CI_SIDEBAR_BOTTOM,
            &crate::central_icons::CI_SIDEBAR_RIGHT,
        ];
        let right_icon_color = k.c.text_muted;
        for (i, ic) in icons.iter().enumerate() {
            let toggle = i == 0;
            bar = bar.child(
                el().key(format!("tab-right-{i}"))
                    .role("button")
                    .label(if toggle { "Toggle environment panel" } else { "Toggle right sidebar" })
                    .size(28.0, 28.0)
                    .center()
                    .radius(6.0)
                    .child(rune::icon(*ic, 16.0).color(right_icon_color))
                    .on_press(move |s: &mut ShellState| {
                        if toggle {
                            s.env_panel_open = !s.env_panel_open;
                            if s.env_panel_open {
                                crate::commands::send(crate::commands::ShellCommand::FetchLocalServers);
                            }
                        } else {
                            toggle_right_sidebar(s);
                        }
                    }),
            );
        }
    }
    if dock_width > 0.0 {
        bar = bar
            .child(el().key("dock-header-space").w((dock_width - 36.0).max(0.0)))
            .child(
                el().key("dock-collapse")
                    .role("button")
                    .label("Collapse panel")
                    .size(28.0, 28.0)
                    .center()
                    .child(rune::icon(&central_icons::CI_SIDEBAR_RIGHT, 16.0).color(k.c.text_muted))
                    .on_press(toggle_right_sidebar),
            );
    }
    row().key("tab-bar")
        .w_full()
        .h(HEADER_HEIGHT)
        .window_drag()
        .child(left_el)
        .child(bar)
}

fn toggle_right_sidebar(s: &mut ShellState) {
    s.env_panel_open = false;
    s.dock_chooser_open = !s.dock_chooser_open && s.dock_panes.is_empty();
    s.dock_panes.clear();
    s.dock_active.clear();
}

fn env_row(icon: &'static rune::Icon, label: &str, trailing: &str, k: &Kit) -> El {
    let mut r = row().key(format!("env-row-{label}"))
        .w_full()
        .h(30.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .radius(6.0)
        .child(rune::icon(icon, 13.0).color(k.c.text_muted))
        .child(
            el().key(format!("env-label-{label}")).grow(1.0).child(
                text(label.to_string()).font(type_::body()).color(k.c.text_base),
            ),
        );
    if !trailing.is_empty() {
        r = r.child(
            text(trailing.to_string()).font(type_::body()).color(k.c.text_muted),
        );
    }
    r.into()
}

fn env_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream: the environment panel is a floating card anchored top-right
    // below the chrome row, not a docked sidebar panel.
    if !s.env_panel_open {
        return el().key("env-overlay-none").w(0.0).h(0.0).into();
    }
    el().key("env-overlay")
        .pin(None, Some(HEADER_HEIGHT + 12.0), Some(15.0), None)
        .child(env_panel(s, k))
        .into()
}

fn env_panel(s: &ShellState, k: &Kit) -> El {
    let enabled = |key: &str| s.settings_toggles.get(key).copied().unwrap_or(true);
    let heading = |title: &'static str| {
        el().key(format!("env-section-{title}"))
            .h(26.0)
            .items_center()
            .px(8.0)
            .child(text(title).font(type_::body()).color(k.c.text_faint))
    };
    let mut panel = col().key("env-panel")
        .w(292.0)
        .radius(12.0)
        .px(8.0)
        .py(8.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            row().key("env-header")
                .w_full()
                .items_center()
                .child(heading("Environment"))
                .child(el().key("env-space").grow(1.0))
                .child(
                    el().key("env-configure")
                        .role("button")
                        .label("Panel sections")
                        .size(24.0, 24.0)
                        .center()
                        .child(rune::icon(&central_icons::CI_SETTINGS_GEAR_4, 13.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.env_panel_open = false;
                            open_settings_surface(s);
                            s.settings_section = "layout".into();
                        }),
                ),
        )
        .child(
            env_row(&central_icons::CI_GLOBE, "Local Servers", &s.local_servers.len().to_string(), k)
                .role("button")
                .label("Local Servers")
                .hover_fill(k.c.layer_02)
                .on_press(|s: &mut ShellState| s.env_servers_expanded = !s.env_servers_expanded),
        );
    if s.env_servers_expanded {
        for server in &s.local_servers {
            panel = panel.child(env_row(
                &rune_theme_opencode::icons::TERMINAL,
                &server.display_name,
                &project_menu::local_server_address_label(server),
                k,
            ).key(format!("env-server-{}", server.id)));
        }
    }
    if enabled("env-usage") && !s.quota_value.is_empty() {
        panel = panel.child(heading("Usage"))
            .child(env_row(&central_icons::CI_GAUGE, &s.quota_title, &s.quota_value, k));
    }
    if enabled("env-editor") {
        let editor_label = match s.preferred_editor.as_deref() {
            Some(id) => format!("Open in {id}"),
            None => "Open in editor".to_string(),
        };
        panel = panel
            .child(el().key("env-editor-divider").w_full().h(1.0).mt(6.0).mb(6.0).fill(k.c.border_base))
            .child(heading("Editor"))
            .child(
                env_row(&rune_theme_opencode::icons::PROMPT, "Editor view", "", k)
                    .role("button")
                    .label("Editor view")
                    .on_press(|s: &mut ShellState| {
                        s.env_panel_open = false;
                        workspace_dock::toggle_dock_pane(s, "explorer");
                    }),
            )
            .child(
                env_row(&central_icons::CI_EXTERNAL, &editor_label, "", k)
                    .role("button")
                    .label(editor_label)
                    .on_press(|s: &mut ShellState| {
                        s.env_panel_open = false;
                        if let Some(path) = bridge::provider_discovery_cwd(s)
                            .or_else(|| s.projects.iter().find(|p| p.kind == "project").map(|p| p.root.clone()))
                        {
                            crate::commands::send(crate::commands::ShellCommand::OpenPathInEditor(path));
                        } else {
                            crate::commands::send(crate::commands::ShellCommand::OpenProjectDialog);
                        }
                    }),
            );
    }
    panel.into()
}

fn toast_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream ui/toast.tsx non-compact: items-start, icon top-left, title
    // font-normal, description 72%, inline ghost action buttons, close top-right.
    if s.toasts.is_empty() {
        return el().key("toasts-empty").h(0.0);
    }
    let mut stack = col().key("toast-stack").gap(8.0).items_center();
    for t in s.toasts.iter().rev().take(3).rev() {
        let id = t.id;
        let provider_actions = t.provider_actions;
        let action_label = t.action_label.clone();
        let action_thread_id = t.action_thread_id.clone();
        let canvas_id = t.action_canvas_id.clone();
        let action_path = t.action_path.clone();
        let archive_cleanup_sequence = t.archive_cleanup_sequence;
        let mut text_col = col().key(format!("toast-text-{id}"))
            .grow(1.0)
            .gap(2.0)
            .child(text(t.title.clone()).font(type_::body()).color(k.c.text_base))
            .child(text(t.body.clone()).font(type_::body()).color(k.c.text_muted).wrap());
        if provider_actions {
            // upstream: "Review updates" navigates to settings/providers;
            // "Update all" runs every one-click update.
            text_col = text_col.child(
                row().key(format!("toast-actions-{id}"))
                    .gap(2.0)
                    .mt(6.0)
                    .child(
                        el().key(format!("toast-review-{id}"))
                            .role("button")
                            .label("Review updates")
                            .px(6.0)
                            .py(2.0)
                            .radius(6.0)
                            .child(text("Review updates".to_string()).font(type_::body()).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                s.toasts.retain(|x| x.id != id);
                                s.surface = "settings".into();
                                s.settings_section = "providers".into();
                            }),
                    )
                    .child(
                        el().key(format!("toast-updateall-{id}"))
                            .role("button")
                            .label("Update all")
                            .px(6.0)
                            .py(2.0)
                            .radius(6.0)
                            .child(text("Update all".to_string()).font(type_::body()).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                let providers: Vec<String> = s
                                    .provider_rows
                                    .iter()
                                    .filter(|p| p.update_available)
                                    .map(|p| p.provider.clone())
                                    .collect();
                                for p in providers {
                                    crate::commands::send(crate::commands::ShellCommand::UpdateProvider(p));
                                }
                                s.toasts.retain(|x| x.id != id);
                            }),
                    ),
            );
        }
        if !action_label.is_empty() && (!action_thread_id.is_empty() || !action_path.is_empty() || canvas_id.is_some()) {
            let action_tid = action_thread_id.clone();
            let action_target_path = t.action_path.clone();
            text_col = text_col.child(
                row().key(format!("toast-generic-actions-{id}"))
                    .gap(2.0)
                    .mt(6.0)
                    .child(
                        el().key(format!("toast-action-{id}"))
                            .role("button")
                            .label(action_label.clone())
                            .focusable(true)
                            .px(6.0)
                            .py(2.0)
                            .radius(6.0)
                            .child(text(action_label).font(type_::body()).color(k.c.text_base))
                            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                                if let Some(target) = &canvas_id {
                                    if !s.canvas_library.updating {
                                        s.canvas_library.update(serde_json::json!({"id":target,"archived":false}));
                                    }
                                } else if !action_tid.is_empty() {
                                    if crate::commands::archive_undo_pending(&action_tid) {
                                        return;
                                    }
                                    crate::commands::begin_archive_undo(&action_tid, tx.clock());
                                    crate::commands::send(
                                        crate::commands::ShellCommand::UnarchiveThread(
                                            action_tid.clone(),
                                        ),
                                    );
                                } else if !action_target_path.is_empty() {
                                    crate::commands::send(
                                        crate::commands::ShellCommand::OpenPathInEditor(
                                            action_target_path.clone(),
                                        ),
                                    );
                                    s.toasts.retain(|x| x.id != id);
                                }
                            }),
                    ),
            );
        }
        stack = stack.child(
            motion::toast_motion(
                row().key(format!("toast-{id}"))
                    .w(432.0)
                    .px(16.0)
                    .py(16.0)
                    .gap(8.0)
                    .items_start()
                    .fill(k.c.layer_02)
                    .border(1.0, k.c.border_base)
                    .radius(16.0)
                    .on_focus_within_change(
                        |s: &mut ShellState, _focused, tx: &mut rune::Tx| {
                            crate::commands::sync_archive_cleanup_timers(s, tx.clock(), tx);
                        },
                    )
                    .child(
                        el().key(format!("toast-icon-{id}"))
                            .size(16.0, 16.0)
                            .center()
                            .child(
                                rune::icon(&rune_theme_opencode::icons::WARNING, 14.0)
                                    .color(k.c.text_muted),
                            ),
                    )
                    .child(text_col)
                    .child(
                        el().key(format!("toast-close-{id}"))
                            .role("button")
                            .label("Dismiss")
                            .focusable(true)
                            .size(20.0, 20.0)
                            .center()
                            .child(
                                rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0)
                                    .color(k.c.text_muted),
                            )
                            .on_press(move |s: &mut ShellState| {
                                if !action_thread_id.is_empty() {
                                    if crate::commands::archive_undo_pending(&action_thread_id) {
                                        return;
                                    }
                                    s.toasts.retain(|x| x.id != id);
                                    if let Some(sequence) = archive_cleanup_sequence {
                                        crate::commands::send(
                                            crate::commands::ShellCommand::ArchiveCleanupDismissed(
                                                action_thread_id.clone(),
                                                sequence,
                                            ),
                                        );
                                    }
                                } else {
                                    s.toasts.retain(|x| x.id != id);
                                }
                            }),
                    ),
            ),
        );
    }
    el().key("toast-overlay")
        .pin(Some(0.0), Some(49.0), Some(0.0), None)
        .center()
        .child(stack)
        .into()
}

fn design_surface(s: &ShellState, dark: bool, k: &Kit, pane_width: f32, win_h: f32, scale: f32) -> El {
    if s.canvas_library.visible {
        return canvas_library::surface(&s.canvas_library, k, pane_width);
    }
    if s.billing_access == "granted" || s.canvas.unlocked_local {
        return crate::design_canvas::design_editor_surface(s, k, pane_width, win_h, scale);
    }
    // upstream /canvas: empty state bottom-centered — palette glyph in a rounded
    // square, bold Alto (Pro) line, caption, black upgrade button. no sidebar.
    col().key("design")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(el().key("design-flex").grow(1.0))
        .child(
            row().key("design-center-row")
                .w_full()
                .center()
                .child(
                    col().key("design-empty")
                        .w(460.0)
                        .pb(0.0)
                        .items_center()
                        .gap(4.0)
                        .child(
                            // upstream EmptyMedia variant icon: a card stack — two
                            // smaller cards peeking out behind the main 36px one.
                            el().key("design-icon-stack")
                                .size(48.0, 36.0)
                                .child(
                                    el().key("design-icon-back-l")
                                        .size(30.0, 30.0)
                                        .radius(7.0)
                                        .border(1.0, k.c.border_base)
                                        .fill(k.c.layer_01)
                                        .pin(Some(0.0), Some(3.0), None, None),
                                )
                                .child(
                                    el().key("design-icon-back-r")
                                        .size(30.0, 30.0)
                                        .radius(7.0)
                                        .border(1.0, k.c.border_base)
                                        .fill(k.c.layer_01)
                                        .pin(Some(18.0), Some(3.0), None, None),
                                )
                                .child(
                                    el().key("design-icon")
                                        .size(36.0, 36.0)
                                        .radius(8.0)
                                        .border(1.0, k.c.border_base)
                                        .fill(k.c.layer_01)
                                        .center()
                                        .pin(Some(6.0), Some(0.0), None, None)
                                        .child(rune::icon(&crate::central_icons::CI_COLOR_PALETTE, 18.0).color(k.c.text_base)),
                                ),
                        )
                        .child(el().key("design-gap").h(16.0))
                        .child(
                            text("Synara Design is part of Synara Alto (Pro)".to_string())
                                .font(type_::ui_lg_semibold())
                                .color(k.c.text_base),
                        )
                        .child(
                            text("Design with your agents beside the chat. Your\ndesigns stay saved and come back when Alto\n(Pro) is active on this computer\u{2019}s account.".to_string())
                                .font(type_::body().lh(type_::body().size * 1.375))
                                .color(k.c.text_muted)
                                .w(384.0)
                                .wrap()
                                .align(rune::Align::Center),
                        )
                        .child(el().key("design-gap2").h(16.0))
                        .child(
                            row().key("design-actions")
                                .gap(4.0)
                                .items_center()
                                .child(
                                    el().key("design-upgrade")
                                        .role("button")
                                        .label("Upgrade to Alto (Pro)".to_string())
                                        .px(12.0)
                                        .h(28.0).center()
                                        .radius(10.0)
                                        .fill(crate::theme::c(if dark { "#fcfcfc" } else { "#0e0e0e" }))
                                        .child(
                                            text("Upgrade to Alto (Pro)".to_string())
                                                .font(type_::body().lh(type_::body().size * 1.375))
                                                .color(crate::theme::c(if dark { "#0e0e0e" } else { "#fcfcfc" })),
                                        )
                                        .on_press(|s: &mut ShellState| {
                                            s.surface = "settings".into();
                                            s.settings_section = "alto".into();
                                            crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                                        }),
                                ),
                        ),
                ),
        )
        .child(el().key("design-flex2").grow(1.0))
        .into()
}

fn synmate_pixels(dark: bool) -> &'static rune::Pixels {
    use std::sync::OnceLock;
    static INK: OnceLock<rune::Pixels> = OnceLock::new();
    static PAPER: OnceLock<rune::Pixels> = OnceLock::new();
    let slot = if dark { &PAPER } else { &INK };
    slot.get_or_init(|| {
        let raw = if dark {
            include_bytes!("../assets/synmate-paper-96.png").as_slice()
        } else {
            include_bytes!("../assets/synmate-ink-96.png").as_slice()
        };
        let (w, h, rgba) = rune_image::png_rgba_bytes(raw).expect("synmate mascot png");
        rune::Pixels::from_rgba(w, h, rgba)
    })
}

fn synmate_mascot(key: &str, size: f32, dark: bool) -> El {
    // upstream SynMate mascot: baked soft-3D body plus live eyes. Positions/radii
    // are mascotFaces.generated `synara`, transformed by fit .8683 and figure .95.
    let scale = size / 100.0;
    let eye = if dark { crate::theme::c("#17151d") } else { crate::theme::c("#f6f3ee") };
    let eye_el = |name: &str, cx: f32, cy: f32, rx: f32, ry: f32, turn_deg: f32| {
        let w = rx * 2.0 * scale;
        let h = ry * 2.0 * scale;
        el().key(format!("{key}-{name}"))
            .pin(Some((cx - rx) * scale), Some((cy - ry) * scale), None, None)
            .size(w, h)
            .radius(w * 0.5)
            .fill(eye)
            .rotate(turn_deg.to_radians())
    };
    el().key(key.to_string())
        .size(size, size)
        .child(
            el().key(format!("{key}-body"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .pixels_fit(synmate_pixels(dark), rune::SurfaceFit::Fill),
        )
        .child(eye_el("eye-left", 55.19, 42.64, 5.80, 11.34, -29.62))
        .child(eye_el("eye-right", 71.48, 35.50, 3.94, 11.40, -29.52))
}

fn intro_mate_pixels(shape: &str) -> &'static rune::Pixels {
    use std::sync::OnceLock;
    static PIXELS: OnceLock<std::collections::HashMap<&'static str, rune::Pixels>> = OnceLock::new();
    let map = PIXELS.get_or_init(|| {
        let assets: [(&'static str, &'static [u8]); 6] = [
            ("circle", include_bytes!("../assets/mate-circle-blue-96.png").as_slice()),
            ("star", include_bytes!("../assets/mate-star-purple-96.png").as_slice()),
            ("drop", include_bytes!("../assets/mate-drop-orange-96.png").as_slice()),
            ("hexagon", include_bytes!("../assets/mate-hexagon-teal-96.png").as_slice()),
            ("pill", include_bytes!("../assets/mate-pill-yellow-96.png").as_slice()),
            ("clover", include_bytes!("../assets/mate-clover-green-96.png").as_slice()),
        ];
        let mut map = std::collections::HashMap::new();
        for (shape, raw) in assets {
            let (w, h, rgba) = rune_image::png_rgba_bytes(raw).expect("mate mascot png");
            map.insert(shape, rune::Pixels::from_rgba(w, h, rgba));
        }
        map
    });
    map.get(shape).expect("intro mate shape")
}

fn intro_mate_mascot(key: &str, shape: &str, size: f32) -> El {
    // fit/x/y/turn/rx/ry from upstream mascotFaces.generated for each shape.
    let (fit, left, right) = match shape {
        "circle" => (1.0, (53.40, 41.96, -26.59, 5.52, 10.66), (69.87, 35.08, -26.59, 4.34, 10.69)),
        "star" => (0.8469, (52.86, 48.08, -26.03, 4.74, 9.17), (67.12, 42.18, -30.08, 3.93, 9.05)),
        "drop" => (0.8478, (50.05, 46.92, -27.34, 5.25, 10.00), (65.32, 40.36, -26.27, 3.85, 10.22)),
        "hexagon" => (0.9630, (53.59, 42.01, -26.53, 5.43, 10.50), (69.87, 35.23, -26.85, 4.33, 10.49)),
        "pill" => (0.8902, (51.55, 37.03, -27.44, 5.04, 9.68), (66.51, 30.65, -25.13, 3.97, 9.80)),
        "clover" => (0.9272, (53.93, 42.34, -26.38, 5.10, 9.90), (69.41, 35.95, -27.22, 4.22, 9.80)),
        _ => unreachable!("unknown intro mate shape"),
    };
    let figure = 0.95 * fit;
    let scale = size / 100.0;
    let eye = crate::theme::c("#f6f3ee");
    let eye_el = |name: &str, data: (f32, f32, f32, f32, f32)| {
        let (x, y, turn, rx, ry) = data;
        let cx = 50.0 + figure * (x - 50.0);
        let cy = 52.0 + figure * (y - 50.0);
        let rx = rx * figure;
        let ry = ry * figure;
        let w = rx * 2.0 * scale;
        let h = ry * 2.0 * scale;
        el().key(format!("{key}-{name}"))
            .pin(Some((cx - rx) * scale), Some((cy - ry) * scale), None, None)
            .size(w, h)
            .radius(w * 0.5)
            .fill(eye)
            .rotate(turn.to_radians())
    };
    el().key(key.to_string())
        .size(size, size)
        .child(
            el().key(format!("{key}-body"))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .pixels_fit(intro_mate_pixels(shape), rune::SurfaceFit::Fill),
        )
        .child(eye_el("eye-left", left))
        .child(eye_el("eye-right", right))
}

fn synbot_surface(s: &ShellState, k: &Kit) -> El {
    let sign_in_label = "Sign in to Synara on the computer running Mates.";
    let gated = s.account_state == "signed-out";
    // upstream synbot: left sidebar (title + Beta badge, avatar tile, My bots section,
    // create row, title action) + main conversation column with the intro bubble.
    let sidebar = if gated {
        col().key("synbot-sidebar")
        .w(SIDEBAR_WIDTH)
            .fill(crate::theme::of(s.ui_dark_theme()).sidebar)
        .h_full()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .px(14.0)
        .py(12.0)
        .gap(10.0)
        .child(
            row().key("synbot-sb-header")
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    el().key("synbot-sb-title").child(
                        text("Mates".to_string()).font(display_font(17.0)).color(k.c.text_base),
                    ),
                )
                .child(
                    el().key("synbot-beta")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(k.c.layer_02)
                        .child(text("Beta".to_string()).font(type_::mono_caption()).color(k.c.text_muted)),
                ),
        )
        .child(
            text(sign_in_label)
                .w(224.0)
                .font(type_::ui_sm())
                .color(k.c.text_muted)
                .wrap(),
        )
    } else {
col().key("synbot-sidebar")
        .w(SIDEBAR_WIDTH)
            .fill(crate::theme::of(s.ui_dark_theme()).sidebar)
        .h_full()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .px(14.0)
        .py(12.0)
        .gap(10.0)
        .child(
            row().key("synbot-sb-header")
                .w_full()
                .items_center()
                .child(
                    el().key("synbot-sb-title").child(
                        text("Mates".to_string()).font(display_font(17.0)).color(k.c.text_base),
                    ),
                )
                .child(
                    el().key("synbot-beta")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(k.c.layer_02)
                        .child(text("Beta".to_string()).font(type_::mono_caption()).color(k.c.text_muted)),
                )
                .child(el().key("synbot-sb-title-spacer").grow(1.0))
                .child(
                    el().key("synbot-new-mate-title")
                        .role("button")
                        .label("New mate")
                        .size(24.0, 24.0)
                        .center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 11.0).color(k.c.text_muted)),
                ),
        )
        .child(
            col().key("synbot-avatar-tile")
                .w_full()
                .items_center()
                .py(8.0)
                .gap(6.0)
                .child(
                    synmate_mascot("synbot-avatar-img", 56.0, s.ui_dark_theme()),
                )
                .child(text("SynMate".to_string()).font(type_::body()).color(k.c.text_base)),
        )
        .child(el().key("synbot-sb-gap1").h(6.0))
        .child(text("My mates".to_string()).font(type_::body()).color(k.c.text_muted))
        .child(
            text("No mates yet. Create one, or start with a ready-made team of mates.".to_string())
                .font(type_::body())
                .color(k.c.text_faint)
                .w(220.0)
                .wrap(),
        )
        .child(
            el().key("synbot-create-team")
                .role("button")
                .label("Create a team of mates".to_string())
                .w_fit()
                .px(10.0)
                .py(5.0)
                .radius(7.0)
                .fill(k.c.layer_02)
                .child(text("Create a team of mates".to_string()).font(type_::body()).color(k.c.text_base)),
        )
        .child(el().key("synbot-sb-flex").grow(1.0))
    };

    let gate = col().key("synbot-gate")
        .pb(36.0)
        .grow(1.0)
        .h_full()
        .fill(k.c.bg_base)
        .center()
        .child(
            col().key("synbot-gate-col")
                .w(380.0)
                .items_center()
                .child(
                    synmate_mascot("synbot-gate-mascot", 48.0, s.ui_dark_theme()),
                )
                .child(el().key("synbot-gate-gap1").h(10.0))
                .child(
                    row().key("synbot-gate-title-row")
                        .gap(8.0)
                        .items_center()
                        .child(
                            text(sign_in_label)
                                .font(type_::ui_lg())
                                .color(k.c.text_base),
                        )
                        .child(
                            el().key("synbot-gate-beta")
                                .px(6.0)
                                .py(2.0)
                                .radius(5.0)
                                .fill(k.c.layer_02)
                                .child(text("Beta".to_string()).font(type_::mono_caption()).color(k.c.text_muted)),
                        ),
                )
                .child(el().key("synbot-gate-gap2").h(18.0))
                .child(
                    row().key("synbot-gate-actions")
                        .gap(10.0)
                        .items_center()
                        .child(
                            el().key("synbot-gate-signin")
                                .role("button")
                                .label("Sign in")
                                .on_press(|_: &mut ShellState| {
                                    crate::commands::send(crate::commands::ShellCommand::SignInSso("google".into()));
                                })
                                .px(16.0)
                                .py(7.0)
                                .radius(16.0)
                                .fill(if s.ui_dark_theme() { crate::theme::c("#f5f5f5") } else { crate::theme::c("#1c1c1e") })
                                .child(
                                    text("Sign in".to_string())
                                        .font(type_::label_medium())
                                        .color(if s.ui_dark_theme() { crate::theme::c("#171717") } else { crate::theme::c("#f5f5f5") }),
                                ),
                        )
                ),
        );

    let main = if gated {
        gate
    } else {
    col().key("synbot-main")
        .grow(1.0)
        .h_full()
        .fill(k.c.bg_base)
        .child(el().key("synbot-topgap").h(46.0))
        .child(
            row().key("synbot-transcript-row")
                .w_full()
                .center()
                .child(
                    col().key("synbot-col")
                        .w(736.0)
                        .gap(4.0)
                        .child(
                            row().key("synbot-intro-ts-row")
                                .w_full()
                                .justify_center()
                                .child(
                                    text("3:47 AM".to_string())
                                        .font(type_::mono_caption())
                                        .color(k.c.text_faint),
                                ),
                        )
                        .child(
                            el().key("synbot-intro")
                                .max_w(600.0)
                                .px(13.0)
                                .py(9.0)
                                .radius(14.0)
                                .fill(k.c.layer_02)
                                .child(
                                    text("Ask for anything. SynMate routes the work to the right mate and tells you how it went.".to_string())
                                        .font(type_::body())
                                        .color(k.c.text_base)
                                        .w(574.0)
                                        .wrap(),
                                ),
                        ),
                ),
        )
        .child(el().key("synbot-flex2").grow(1.0))
        .child(
            row().key("synbot-composer-row")
                .w_full()
                .center()
                .pb(14.0)
                .child(
                    row().key("synbot-composer")
                        .w(702.0)
                        .px(12.0)
                        .py(10.0)
                        .radius(19.2)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_01)
                        .items_center()
                        .gap(10.0)
                        .child(
                            el().key("synbot-plus")
                                .role("button")
                                .label("Add".to_string())
                                .size(24.0, 24.0)
                                .center()
                                .child(rune::icon(&rune_theme_opencode::icons::PLUS, 12.0).color(k.c.text_muted)),
                        )
                        .child(
                            text("Message SynMate".to_string()).font(type_::body()).color(k.c.text_faint),
                        )
                        .child(el().key("synbot-cspacer").grow(1.0))
                        .child(
                            el().key("synbot-send")
                                .size(28.0, 28.0)
                                .radius(14.0)
                                .fill(k.c.layer_02)
                                .center()
                                .child(rune::icon(&rune_theme_opencode::icons::ARROW_UP, 12.0).color(k.c.text_muted)),
                        ),
                ),
        )
    };

    row().key("synbot")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(if s.sidebar_hidden { el().key("mates-sidebar-hidden").w(0.0).into() } else { sidebar })
        .child(main)
        .into()
}
fn placeholder_surface(name: &str, k: &Kit) -> El {
    col().key(format!("surface-{name}"))
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .px(28.0)
        .py(20.0)
        .child(
            text(name.to_string()).font(rune::TextStyle::new(24.0, 600.0)).color(k.c.text_base),
        )
        .into()
}

fn runtime_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream composer permission picker: rows for the two runtime modes.
    if !s.runtime_menu_open {
        return el().key("runtime-menu-none");
    }
    let mut panel = motion::popover_motion(
        col().key("runtime-menu")
            .w(220.0)
            .py(4.0)
            .px(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    );
    for (mode, label, desc) in [
        ("full-access", "Full access", "Agent acts without asking"),
        ("approval-required", "Approval required", "Ask before sensitive actions"),
    ] {
        let selected = s.runtime_mode == mode;
        panel = panel.child(
            row().key(format!("runtime-{mode}"))
                .role("button")
                .label(label)
                .focusable(true)
                .press_on_return()
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(
                    col().key(format!("runtime-text-{mode}"))
                        .grow(1.0)
                        .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
                        .child(text(desc.to_string()).font(type_::mono_caption()).color(k.c.text_faint)),
                )
                .child(if selected {
                    text("\u{2713}".to_string()).font(type_::body()).color(k.c.text_base)
                } else {
                    text("".to_string()).font(type_::body()).color(k.c.text_base)
                })
                .on_press(move |s: &mut ShellState| {
                    s.runtime_mode = mode.into();
                    s.runtime_menu_open = false;
                }),
        );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "runtime-mode-chip",
        rune_kit::Placement::TopStart,
        4.0,
    )
}

fn mates_intro_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    // upstream MatesIntro feature sheet: 480px card, full-bleed 268px hero band,
    // mascot ring, centered pitch and capsule actions.
    let dark = s.ui_dark_theme();
    let hero_bg = crate::theme::c(if dark { "#17151d" } else { "#f6f3ee" });
    let ring: [(f32, f32, &str); 6] = [
        (-78.0, -84.0, "circle"),
        (78.0, -84.0, "star"),
        (152.0, 0.0, "drop"),
        (78.0, 84.0, "hexagon"),
        (-78.0, 84.0, "pill"),
        (-152.0, 0.0, "clover"),
    ];
    let mut ring_box = el().key("mates-intro-ring").w_full().h_full();
    for (idx, (x, y, shape)) in ring.iter().enumerate() {
        ring_box = ring_box.child(
            el().key(format!("mates-intro-orbit-{idx}"))
                .pin(Some(240.0 + x - 30.0), Some(134.0 + y - 30.0), None, None)
                .child(intro_mate_mascot(&format!("mates-intro-mate-{shape}"), shape, 60.0)),
        );
    }
    ring_box = ring_box.child(
        el().key("mates-intro-main-pos")
            .pin(Some(194.0), Some(88.0), None, None)
            .child(synmate_mascot("mates-intro-main", 92.0, dark)),
    );
    let card = col().key("mates-intro-card")
        .w(480.0)
        .radius(20.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            el().key("mates-intro-hero")
                .w_full()
                .h(268.0)
                .fill(hero_bg)
                .center()
                .child(ring_box),
        )
        .child(
            col().key("mates-intro-copy")
                .px(40.0)
                .pt(28.0)
                .pb(32.0)
                .items_center()
                .gap(8.0)
                .child(text("Say hi to your mates".to_string()).font(rune::TextStyle::new(20.0, 600.0)).color(k.c.text_base))
                .child(
                    text("Little teammates that take a job, work on their own and come back with the result. Give each one a name, a face and a task.".to_string())
                        .w(380.0)
                        .wrap()
                        .font(type_::body())
                        .color(k.c.text_muted),
                )
                .child(
                    row().key("mates-intro-actions")
                        .pt(18.0)
                        .gap(12.0)
                        .child(
                            el().key("mates-intro-dismiss")
                                .role("button")
                                .label("Not now")
                                .px(20.0)
                                .py(9.0)
                                .radius(9999.0)
                                .fill(k.c.layer_02)
                                .child(text("Not now".to_string()).font(type_::body()).color(k.c.text_base))
                                .on_press(|s: &mut ShellState| {
                                    s.mates_intro_open = false;
                                    crate::mark_mates_intro_seen();
                                }),
                        )
                        .child(
                            el().key("mates-intro-create")
                                .role("button")
                                .label("Create your first mate")
                                .px(20.0)
                                .py(9.0)
                                .radius(9999.0)
                                .fill(k.c.text_base)
                                .child(text("Create your first mate".to_string()).font(type_::body()).color(k.c.bg_base))
                                .on_press(|s: &mut ShellState| {
                                    s.mates_intro_open = false;
                                    crate::mark_mates_intro_seen();
                                }),
                        ),
                ),
        );
    let x = ((win_w - 480.0) * 0.5).max(0.0);
    let card_h = 268.0 + 190.0;
    let y = ((win_h - card_h) * 0.5).max(0.0);
    el().key("mates-intro-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("mates-intro-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

fn view(s: &ShellState, cx: &mut Cx<ShellState>) -> El {
    type_scale::with_size(s.chat_font_size_px, || render_view(s, cx))
}

fn render_view(s: &ShellState, cx: &mut Cx<ShellState>) -> El {
    sync_runtime_system_dark(cx.system_dark());
    let win_w = cx.window_size().0;
    let win_h = cx.window_size().1;
    let mut k = rune_theme_opencode::kit(s.ui_dark_theme()).clone();
    let th = crate::theme::of(s.ui_dark_theme());
    k.c.bg_base = th.background;
    k.c.text_base = th.foreground;
    k.c.text_muted = th.muted_foreground;
    k.c.text_faint = th.faint;
    k.c.border_base = th.border;
    k.c.layer_01 = th.card;
    k.c.layer_02 = th.chrome;
    k.c.text_accent = th.accent_orange;
    cx.caption_color(k.c.text_base);
    let caption_trailing = cx.chrome_insets().trailing;
    let window_maximized = cx.is_maximized();
    if s.onboarding_step >= 0 {
        release_hero_cache();
        let onboarding = onboarding::onboarding_overlay(s, &k, win_w, win_h, cx.env().scale, caption_trailing);
        let base = el().key("onboarding-underlay").fill(k.c.bg_base).grow(1.0);
        return frame_root_for_platform(
            rune_kit::root(base, [onboarding]),
            k.c.text_base,
            window_maximized,
            cx.env().scale,
        );
    }
    onboarding::release_caches();
    if !(s.surface == "chat" && s.selected_thread.is_none()) && !design_canvas::chrome::active(s) {
        release_hero_cache();
    }
    // Only build overlays that are actually open instead of allocating 19 empty overlay trees per frame.
    let mut overlays: Vec<El> = Vec::new();
    if design_canvas::chrome::editor_visible(s) {
        overlays.extend(design_canvas::chrome::menu(s, &k, win_w, win_h));
    } else if s.surface == "design" {
        overlays.extend(canvas_library::menu(s, &k, win_w, win_h));
    }
    if win_w < COMPACT_WIDTH && s.compact_rail_open {
        overlays.push(
            el().key("compact-rail-overlay")
                .pin(Some(0.0), Some(HEADER_HEIGHT), Some(0.0), Some(0.0))
                .child(
                    el().key("compact-rail-dismiss")
                        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .fill(crate::theme::c("#000000").alpha(0.35))
                        .on_press(|s: &mut ShellState| s.compact_rail_open = false),
                )
                .child(rail(s, &k)),
        );
    }
    if s.picker_open && !s.hub_form.open {
        overlays.push(picker::picker_overlay(s, &th, &k));
    }
    if s.picker_open && !s.picker_trait_menu.is_empty() {
        overlays.push(picker::trait_menu_overlay(s, &th, &k));
    }
    if s.effort_bars_ladder_open {
        overlays.push(composer::effort_ladder_overlay(s, &th, &k));
    }
    if s.fast_badge_tooltip_open {
        overlays.push(composer::fast_badge_tooltip_overlay(s, &th, &k));
    }
    if s.context_meter_tooltip_open {
        overlays.push(composer::context_meter_tooltip_overlay(s, &th, &k));
    }
    if s.model_chip_tooltip_open {
        overlays.push(composer::model_chip_tooltip_overlay(s, &th, &k));
    }
    let trimmed_prompt = s.prompt.text.trim_start();
    if !design_canvas::chrome::active(s) && trimmed_prompt.starts_with('/') && !trimmed_prompt.contains([' ', '\n']) {
        overlays.push(composer::slash_overlay(s, &th, &k));
    }
    if s.help_menu_open {
        overlays.push(workspace_sidebar::help_menu(&k));
    }
    if s.more_menu_open {
        overlays.push(more_menu_overlay(s, &k));
    }
    if s.sidebar_surface_menu_open {
        overlays.push(sidebar_surface_menu_overlay(s, &k));
    }
    if s.runtime_menu_open {
        overlays.push(runtime_menu_overlay(s, &k));
    }
    if let Some(menu) = s.general.menu {
        overlays.push(settings::general_menu_overlay(menu, &k));
    }
    if s.default_account_menu_open {
        overlays.push(default_account_menu_overlay(s, &k));
    }
    if s.custom_model_provider_menu_open {
        overlays.push(custom_model_provider_menu_overlay(s, &k));
    }
    if s.extras_menu_open {
        overlays.push(rune_kit::scrim("extras-menu-scrim", close_extras_menu));
        overlays.push(extras_menu_overlay(s, &k));
    }
    if s.account_popover_open {
        overlays.push(account_popover(s, &k));
    }
    if s.tour_step >= 0 {
        overlays.push(tour::tour_overlay(s, &k, win_w, win_h));
    }
    if s.mates_intro_open {
        overlays.push(mates_intro_overlay(s, &k, win_w, win_h));
    }
    if s.env_panel_open {
        overlays.push(env_overlay(s, &k));
    }
    if s.automation_dialog_open {
        overlays.push(automation_dialog_overlay(s, &k, win_w, win_h));
    }
    if s.provider_sign_in.is_some() {
        overlays.push(provider_sign_in_overlay(s, &k, win_w, win_h));
    }
    if s.automation_delete_confirm.is_some() {
        overlays.push(automation_delete_overlay(s, &k, win_w, win_h));
    }
    if s.terminal_close_confirm.is_some() {
        overlays.push(terminal_close_overlay(s, &k, win_w, win_h));
    }
    if s.settings_restore_confirm {
        overlays.push(settings_restore_overlay(s, &k, win_w, win_h));
    }
    if s.feedback_open {
        overlays.push(feedback_dialog_overlay(s, &k, win_w, win_h));
    }
    if s.shortcut_reset_all_confirm {
        overlays.push(shortcut_reset_overlay(s, &k, win_w, win_h));
    }
    if s.shortcut_recorder.is_some() {
        overlays.push(shortcut_recorder_overlay(s, &k, win_w, win_h));
    }
    if s.cr_sort_menu_open {
        overlays.push(cr_sort_menu_overlay(s, &k));
    }
    if s.cr_filter_menu_open {
        overlays.push(cr_filter_menu_overlay(s, &k));
    }
    if s.cr_more_menu_open {
        overlays.push(cr_more_menu_overlay(s, &k));
    }
    if s.cr_merge_menu_open {
        overlays.push(cr_merge_menu_overlay(s, &k));
    }
    if s.cr_detail_menu_open {
        overlays.push(cr_detail_menu_overlay(s, &k));
    }
    if s.thread_menu.is_some() {
        overlays.push(thread_menu_overlay(s, &k));
    }
    if s.project_menu.is_some() {
        overlays.push(project_menu_overlay(s, &k));
    }
    if s.archive_project_confirm.is_some() {
        overlays.push(archive_project_confirm_overlay(s, &k, win_w, win_h));
    }
    if s.rename_thread.is_some() {
        overlays.push(rename_overlay(s, &k));
    }
    if s.canvas_library.naming.is_some() || s.hub_form.open || s.space_creator_project.is_some() {
        if s.hub_form.open && s.picker_open {
            overlays.push(
                el().key("hub-model-picker")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .fill(crate::theme::c("#000000").alpha(0.4))
                    .center()
                    .child(picker::picker_panel(s, &th, &k).modal(true, picker::close_picker)),
            );
        } else {
            overlays.push(space_creator_overlay(s, &k));
        }
    }
    if s.project_run_dialog_project.is_some() {
        overlays.push(project_run_dialog_overlay(s, &k));
    }
    if s.sidebar_palette_open {
        overlays.push(sidebar_palette_overlay(s, &k, win_w, win_h));
    }
    // upstream toast viewport z-index is intentionally above dialogs/menus.
    if !s.toasts.is_empty() {
        overlays.push(toast_overlay(s, &k));
    }
    let base = app_shell(s, &k, win_w, win_h, cx.env().scale, caption_trailing);
    return frame_root_for_platform(rune_kit::root(base, overlays), k.c.text_base, window_maximized, cx.env().scale);
}

fn effort_bars_ladder_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if s.effort_preview_until > 0.0 {
        if clock >= s.effort_preview_until {
            s.effort_preview_until = 0.0;
            if s.effort_bars_preview_index.is_none() {
                s.effort_bars_ladder_open = false;
                changed = true;
            }
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64(s.effort_preview_until - clock));
        }
    }
    if s.effort_bars_hover_due_clock > 0.0 {
        let due = s.effort_bars_hover_due_clock;
        if due <= clock {
            s.effort_bars_hover_due_clock = 0.0;
            if crate::composer::composer_effort_bars_summary(s).is_some() {
                s.effort_bars_ladder_open = true;
            }
            changed = true;
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
    }
    if s.effort_bars_ladder_open && crate::composer::composer_effort_bars_summary(s).is_none() {
        s.effort_bars_ladder_open = false;
        s.effort_bars_hover_due_clock = 0.0;
        s.effort_bars_preview_index = None;
        changed = true;
    }
    changed
}

fn shell_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    preferences::sync_theme_fonts(s, tx);
    s.canvas.poll_viewport(clock, tx);
    let (activation_changed, activation_wake) = project_run_discovery_activation_step(s, clock);
    if let Some(wait) = activation_wake {
        tx.wake_after(wait);
    }
    let (discovery_requests, discovery_wake) =
        project_run_discovery_poll_at(s, std::time::Instant::now());
    if let Some(wait) = discovery_wake {
        tx.wake_after(wait);
    }
    let mut changed = activation_changed || !discovery_requests.is_empty();
    for cwd in discovery_requests {
        crate::commands::send(crate::commands::ShellCommand::DiscoverProjectScripts { cwd });
    }
    changed |= crate::composer::composer_footer_poll(s, clock, tx);
    changed |= terminal_search_poll(s, clock, tx);
    changed |= effort_bars_ladder_poll(s, clock, tx);
    changed |= provider_sign_in_poll(s, clock, tx);
    changed |= fast_badge_tooltip_poll(s, clock, tx);
    changed |= context_meter_tooltip_poll(s, clock, tx);
    changed |= model_chip_tooltip_poll(s, clock, tx);
    changed |= claude_settings_text_poll(s, clock, tx);
    changed |= project_dev_servers_poll(s, clock, tx);
    changed |= crate::commands::sync_archive_cleanup_timers(s, clock, tx);
    changed
}

fn model_chip_tooltip_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if s.model_chip_tooltip_due_clock > 0.0 {
        let due = s.model_chip_tooltip_due_clock;
        if due <= clock {
            s.model_chip_tooltip_due_clock = 0.0;
            if !s.picker_open {
                s.model_chip_tooltip_open = true;
            }
            changed = true;
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
    }
    if s.picker_open && (s.model_chip_tooltip_open || s.model_chip_tooltip_due_clock > 0.0) {
        s.model_chip_tooltip_open = false;
        s.model_chip_tooltip_due_clock = 0.0;
        changed = true;
    }
    changed
}

fn fast_badge_tooltip_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if s.fast_badge_hover_due_clock > 0.0 {
        let due = s.fast_badge_hover_due_clock;
        if due <= clock {
            s.fast_badge_hover_due_clock = 0.0;
            if crate::picker::composer_fast_mode_notice(s).is_some() {
                s.fast_badge_tooltip_open = true;
            }
            changed = true;
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
    }
    if s.fast_badge_tooltip_open && crate::picker::composer_fast_mode_notice(s).is_none() {
        s.fast_badge_tooltip_open = false;
        s.fast_badge_hover_due_clock = 0.0;
        changed = true;
    }
    changed
}

fn context_meter_tooltip_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let mut changed = false;
    if s.context_meter_hover_due_clock > 0.0 {
        let due = s.context_meter_hover_due_clock;
        if due <= clock {
            s.context_meter_hover_due_clock = 0.0;
            if crate::composer::composer_context_window_usage(s).is_some() {
                s.context_meter_tooltip_open = true;
                s.context_meter_opened_clock = clock;
                s.context_meter_opened_by_hover = true;
                s.context_meter_cache_now_ms = crate::context_window::now_ms();
                s.context_meter_cache_refresh_due_clock = clock + 10.0;
            }
            changed = true;
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
    }
    if s.context_meter_tooltip_open && crate::composer::composer_context_window_usage(s).is_none() {
        s.context_meter_tooltip_open = false;
        s.context_meter_hover_due_clock = 0.0;
        s.context_meter_opened_clock = 0.0;
        s.context_meter_opened_by_hover = false;
        s.context_meter_cache_refresh_due_clock = 0.0;
        s.context_meter_tooltip_hovered = false;
        s.context_meter_close_due_clock = 0.0;
        changed = true;
    }
    if s.context_meter_close_due_clock > 0.0 {
        let due = s.context_meter_close_due_clock;
        if due <= clock {
            s.context_meter_close_due_clock = 0.0;
            if s.context_meter_opened_by_hover
                && !s.context_meter_tooltip_hovered
                && !s.context_meter_trigger_hovered
            {
                s.context_meter_tooltip_open = false;
                s.context_meter_opened_clock = 0.0;
                s.context_meter_opened_by_hover = false;
                s.context_meter_cache_refresh_due_clock = 0.0;
                changed = true;
            }
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
    }
    if s.context_meter_tooltip_open
        && composer_cache_details_visible(s)
        && s.context_meter_cache_refresh_due_clock > 0.0
    {
        let due = s.context_meter_cache_refresh_due_clock;
        if due <= clock {
            s.context_meter_cache_now_ms = crate::context_window::now_ms();
            s.context_meter_cache_refresh_due_clock = clock + 10.0;
            changed = true;
        } else {
            tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
        }
    }
    changed
}

fn composer_cache_details_visible(s: &ShellState) -> bool {
    crate::composer::composer_context_window_runtime(s)
        .and_then(|runtime| runtime.claude_cache.as_ref())
        .is_some()
}

fn app_shell(s: &ShellState, k: &Kit, win_w: f32, win_h: f32, env_scale: f32, caption_trailing: f32) -> El {
    let chat_surface = s.surface == "chat";
    let chrome = crate::theme::of(s.ui_dark_theme()).chrome;
    let sidebar_open = chat_surface && !s.sidebar_hidden;
    let compact = win_w < COMPACT_WIDTH;
    let rail_width = if compact { 0.0 } else { RAIL_WIDTH };
    let panel_width = workspace_dock::dock_width(s, win_w - rail_width);
    let pane_width = (win_w - rail_width - FRAME_INSET - panel_width
        - if sidebar_open { SIDEBAR_WIDTH } else { 0.0 }).max(0.0);
    let surface_content: El = if !chat_surface {
        match s.surface.as_str() {
            "inbox" => inbox_surface(s, &k, pane_width),
            "tasks" => tasks_surface(s, &k),
            "codereview" => codereview_surface(s, &k, pane_width),
            "automations" => automations_surface(s, s.ui_dark_theme(), &k),
            "hubs" => hubs::surface(s, &k),
            "plugins" => plugins_surface(s, &k, win_w),
            "design" => design_surface(s, s.ui_dark_theme(), &k, pane_width, win_h, env_scale),
            "synbot" => synbot_surface(s, &k),
            "settings" => settings_surface(s, &k),
            other => placeholder_surface(other, &k),
        }
    } else {
        col().key("main")
            .grow(1.0)
            .min_h(0.0)
            .child(if terminal_workspace_chat_tab_active(s) {
                row().key("workspace-chat-strip")
                    .w_full()
                    .h(34.0)
                    .items_center()
                    .px(6.0)
                    .gap(4.0)
                    .fill(crate::theme::c(if s.ui_dark_theme() { "#111111" } else { "#f5f5f5" }))
                    .child(workspace_surface_tabs(s, &k))
                    .into()
            } else {
                el().key("workspace-chat-strip-hidden").h(0.0).into()
            })
            .child(if s.selected_thread.is_some() && !s.messages.is_empty() {
                transcript(s, &k, win_h)
            } else {
                hero(s, &k, pane_width, win_h, env_scale)
            })
                        // upstream has no backend-connection status bar: the Electron
                        // server is embedded, so "backend unreachable" is not a state
                        // the reference UI can ever show.
                        .child(el().key("statusbar-empty").h(0.0))
                        .child(if s.selected_thread.is_some() && !s.messages.is_empty() {
                            composer::composer_wrap(s, &crate::theme::of(s.ui_dark_theme()))
                        } else {
                            el().key("composer-in-hero").h(0.0).into()
                        })
                        .child(if terminal_workspace_terminal_tab_active(s) {
                            terminal_workspace_overlay(s, &k)
                        } else {
                            el().key("terminal-workspace-closed").h(0.0).into()
                        })
                        .into()
                };
    col().key("root")
        .w_full()
        .h_full()
        .fill(chrome)
        .child(tab_bar(s, k, caption_trailing, panel_width, compact))
        .child(
            row().key("body")
                .grow(1.0)
                .min_h(0.0)
                .children((!compact).then(|| rail(s, k)))
                .child(
                    row().key("below-tabs")
                        .pr(FRAME_INSET)
                        .pb(FRAME_INSET)
                        .grow(1.0)
                        .min_w(0.0)
                        .min_h(0.0)
                        .fill(if s.surface == "chat" || s.surface == "settings" {
                            rune::Color::TRANSPARENT
                        } else {
                            chrome
                        })
                        .child(if s.surface == "chat" && !s.sidebar_hidden {
                            // upstream: the thread sidebar only mounts on chat thread routes;
                            // inbox/tasks are full-width, other surfaces render their own sub-panels.
                            motion::panel_width_slide(motion::sidebar_surface_enter(sidebar(s, &k)))
                        } else {
                            motion::panel_width_slide(el().key("sidebar-hidden").w(0.0))
                        })
                        .child(
                            col().key("content-card")
                                        .grow(1.0)
                                        .shrink()
                                        .min_w(0.0)
                                        .min_h(0.0)
                                        .fill(if s.surface == "settings" && translucent_sidebar_on(s) {
                                            rune::Color::TRANSPARENT
                                        } else {
                                            k.c.bg_base
                                        })
                                        .clip_rounded(13.0)
                                        .corners(if sidebar_open { [0.0, 13.0, 13.0, 0.0] } else { [13.0; 4] })
                                        .border(1.0, k.c.border_base)
                                        .child(
                                            motion::chat_pane_enter(
                                                col().key(format!("surface-pane-{}", s.surface))
                                                    .grow(1.0)
                                                    .w_full()
                                                    .min_w(0.0)
                                                    .min_h(0.0)
                                                    .child(surface_content),
                                            ),
                                        )
                                        .into(),
                                )
                                .child(if panel_width == 0.0 {
                                    motion::dock_width_slide(el().key("dock-closed").w(0.0))
                                } else {
                                    motion::dock_width_slide(dock_panel(s, &k, panel_width))
                                })
                ),
        )

}

/// macOS system appearance: `defaults read -g AppleInterfaceStyle` yields
/// "Dark" only when dark mode is on; anything else means light.
pub fn system_dark_mode() -> bool {
    // test override: SYNARA_FORCE_DARK=1/0 wins over the system appearance
    if let Ok(v) = std::env::var("SYNARA_FORCE_DARK") {
        return v != "0";
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_READ,
        };
        let subkey: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let value: Vec<u16> = "AppsUseLightTheme"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let mut key = 0;
            if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
                return false;
            }
            let mut light = 1u32;
            let mut bytes = std::mem::size_of::<u32>() as u32;
            let status = RegQueryValueExW(
                key,
                value.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                (&mut light as *mut u32).cast::<u8>(),
                &mut bytes,
            );
            RegCloseKey(key);
            return status == 0 && bytes >= 4 && light == 0;
        }
    }
    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("defaults")
            .args(["read", "-g", "AppleInterfaceStyle"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().eq_ignore_ascii_case("dark"))
            .unwrap_or(false);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        true
    }
}

pub(crate) fn bundled_fonts() -> &'static [&'static [u8]] {
    static CAL_SANS: &[u8] = include_bytes!("../assets/cal-sans.ttf");
    #[cfg(not(target_os = "macos"))]
    static INTER_R: &[u8] = include_bytes!("../assets/Inter-Regular.ttf");
    #[cfg(not(target_os = "macos"))]
    static INTER_M: &[u8] = include_bytes!("../assets/Inter-Medium.ttf");
    #[cfg(not(target_os = "macos"))]
    static INTER_SB: &[u8] = include_bytes!("../assets/Inter-SemiBold.ttf");
    #[cfg(target_os = "macos")]
    static FONTS: &[&[u8]] = &[CAL_SANS];
    #[cfg(not(target_os = "macos"))]
    static FONTS: &[&[u8]] = &[CAL_SANS, INTER_R, INTER_M, INTER_SB];
    FONTS
}

fn keybinding_context(s: &ShellState, name: &str) -> bool {
    match name {
        "true" => true,
        "false" => false,
        "isMac" => cfg!(target_os = "macos"),
        "terminalFocus" => s.terminal_input.focused || s.workspace_terminal_input.focused,
        "terminalOpen" => s.terminal_active || terminal_workspace_open(s),
        "terminalWorkspaceOpen" => terminal_workspace_open(s),
        "composerFocus" => !s.picker_open && if design_canvas::chrome::chat_active(s) {
            s.canvas.prompt.focused
        } else {
            s.prompt.focused
        },
        _ => false,
    }
}

fn request_close_dock_terminal(s: &mut ShellState) {
    let (thread_id, terminal_id) = s.dock_terminal_key();
    if should_prompt_for_terminal_close(s, &thread_id, &terminal_id) {
        s.terminal_close_confirm = Some((thread_id, terminal_id));
        return;
    }
    crate::commands::send(crate::commands::ShellCommand::TerminalClose(false));
    if let Some(at) = s.dock_panes.iter().position(|pane| pane == "terminal") {
        s.dock_panes.remove(at);
    }
    if s.dock_active == "terminal" {
        s.dock_active = s.dock_panes.last().cloned().unwrap_or_default();
    }
}

fn visible_thread_indices(s: &ShellState) -> Vec<usize> {
    s.threads
        .iter()
        .enumerate()
        .filter(|(_, thread)| {
            thread.archived_at.is_empty()
                && thread.deleted_at.is_empty()
                && thread.sidechat_source_thread_id.is_empty()
        })
        .map(|(index, _)| index)
        .collect()
}

fn select_thread_by_index(s: &mut ShellState, index: usize) -> bool {
    let visible = visible_thread_indices(s);
    let Some(thread_index) = visible.get(index).copied() else {
        return false;
    };
    let thread_id = s.threads[thread_index].id.clone();
    s.surface = "chat".into();
    crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id));
    true
}

fn cycle_visible_thread(s: &mut ShellState, direction: isize) -> bool {
    let visible = visible_thread_indices(s);
    if visible.is_empty() {
        return false;
    }
    let current_visible = s
        .selected_thread
        .as_deref()
        .and_then(|selected| {
            visible.iter().position(|thread_index| s.threads[*thread_index].id == selected)
        })
        .unwrap_or(0);
    let len = visible.len() as isize;
    let next = (current_visible as isize + direction).rem_euclid(len) as usize;
    select_thread_by_index(s, next)
}

fn cycle_model(s: &mut ShellState, direction: isize) -> bool {
    if s.models.is_empty() {
        return false;
    }
    let current_provider = s
        .models
        .iter()
        .find(|model| model.slug == s.model_slug)
        .map(|model| model.provider.clone())
        .unwrap_or_default();
    let models: Vec<(String, String, String)> = s
        .models
        .iter()
        .filter(|model| {
            provider_enabled(s, &model.provider)
                && (current_provider.is_empty() || model.provider == current_provider)
        })
        .map(|model| (model.provider.clone(), model.slug.clone(), model.name.clone()))
        .collect();
    if models.is_empty() {
        return false;
    }
    let current = models
        .iter()
        .position(|(_, slug, _)| slug == &s.model_slug)
        .unwrap_or(0);
    let len = models.len() as isize;
    let (provider, slug, name) = models[(current as isize + direction).rem_euclid(len) as usize].clone();
    commit_model_selection(s, &provider, &slug, &name);
    true
}

fn open_new_chat_landing(s: &mut ShellState) {
    s.surface = "chat".into();
    s.reset_draft_workspace();
    s.selected_thread = None;
    s.messages.clear();
    s.composer_resume_target_available = false;
    s.transcript_visible_limit = 80;
    if !apply_sticky_model_selection(s) {
        apply_default_or_available_model_selection(s);
    }
}

fn new_chat_with_provider(s: &mut ShellState, provider: &str) -> bool {
    if !provider.is_empty() {
        if !provider_enabled(s, provider) {
            return false;
        }
        let Some(model) = s
            .models
            .iter()
            .find(|model| model.provider == provider)
            .map(|model| (model.slug.clone(), model.name.clone()))
        else {
            return false;
        };
        commit_model_selection(s, provider, &model.0, &model.1);
    }
    crate::commands::send(crate::commands::ShellCommand::NewThread);
    true
}

fn dispatch_keybinding_command(s: &mut ShellState, command: &str, tx: &mut rune::Tx) -> bool {
    match command {
        "sidebar.toggle" => {
            s.sidebar_hidden = !s.sidebar_hidden;
            true
        }
        "sidebar.search" => {
            if s.sidebar_palette_open {
                close_sidebar_palette(s);
            } else {
                open_sidebar_palette(s);
                tx.focus("sidebar-palette-input", false);
            }
            true
        }
        "sidebar.activity" => {
            if s.surface == "inbox" {
                s.surface = "chat".into();
            } else {
                s.surface = "inbox".into();
                crate::commands::send(crate::commands::ShellCommand::FetchRecap);
            }
            true
        }
        "sidebar.addProject" => {
            crate::commands::open_project_folder_dialog(tx);
            true
        }
        "terminal.toggle" => {
            toggle_dock_pane(s, "terminal");
            if s.dock_active == "terminal" {
                tx.focus("terminal-input", false);
            }
            true
        }
        "terminal.new" => {
            if !terminal_workspace_open(s) {
                open_terminal_workspace(s, false);
            }
            set_terminal_workspace_tab(s, "terminal");
            tx.focus("workspace-terminal-input", false);
            true
        }
        "terminal.close" => {
            if s.terminal_input.focused || s.dock_active == "terminal" {
                request_close_dock_terminal(s);
                true
            } else {
                false
            }
        }
        "terminal.workspace.newFullWidth" => {
            open_terminal_workspace(s, true);
            tx.focus("workspace-terminal-input", false);
            true
        }
        "terminal.workspace.closeActive" => {
            if terminal_workspace_open(s) {
                close_terminal_workspace_view(s);
                true
            } else {
                false
            }
        }
        "terminal.workspace.terminal" => {
            if terminal_workspace_open(s) {
                set_terminal_workspace_tab(s, "terminal");
                tx.focus("workspace-terminal-input", false);
                true
            } else {
                false
            }
        }
        "terminal.workspace.chat" => {
            if terminal_workspace_open(s) {
                set_terminal_workspace_tab(s, "chat");
                tx.focus("prompt", false);
                true
            } else {
                false
            }
        }
        "browser.toggle" => {
            toggle_dock_pane(s, "browser");
            true
        }
        "sidechat.toggle" => {
            toggle_dock_pane(s, "sidechat");
            true
        }
        "device.toggle" => {
            toggle_dock_pane(s, "device");
            true
        }
        "settings.usage" => {
            s.surface = "settings".into();
            s.settings_section = "usage".into();
            crate::commands::send(crate::commands::ShellCommand::FetchProviderUsage);
            true
        }
        "chat.newChat" => {
            open_new_chat_landing(s);
            true
        }
        "chat.new" | "chat.newLatestProject" | "chat.newLocal" => {
            crate::commands::send(crate::commands::ShellCommand::NewThread);
            true
        }
        "chat.newClaude" => new_chat_with_provider(s, "claudeAgent"),
        "chat.newCodex" => new_chat_with_provider(s, "codex"),
        "chat.newCursor" => new_chat_with_provider(s, "cursor"),
        "chat.newTerminal" => {
            if let Some(project_id) = terminal_thread_target_project(s) {
                s.surface = "chat".into();
                crate::commands::send(crate::commands::ShellCommand::NewTerminalThread(project_id));
            }
            true
        }
        "modelPicker.toggle" => {
            s.picker_open = true;
            crate::picker::prepare_open(s);
            crate::picker::reveal_active_tab(s, tx);
            true
        }
        "model.effort.next" => {
            if !keybinding_context(s, "composerFocus") || s.interactions.visible(s)
                || !picker::cycle_effort(s)
            {
                return false;
            }
            if composer::composer_effort_bars_summary(s).is_some() {
                s.effort_bars_preview_index = None;
                s.effort_bars_ladder_open = true;
                s.effort_preview_until = tx.clock() + 1.5;
                tx.wake_after(std::time::Duration::from_millis(1500));
            }
            true
        }
        "traitsPicker.toggle" => {
            if (s.surface != "chat" && !design_canvas::chrome::active(s))
                || s.interactions.visible(s) || !picker::has_trait_footer(s)
            {
                return false;
            }
            if s.picker_open && s.picker_traits_only {
                picker::close_picker(s);
            } else {
                picker::prepare_open(s);
                s.picker_open = true;
                s.picker_traits_only = true;
            }
            tx.focus("prompt", false);
            true
        }
        "model.next" => cycle_model(s, 1),
        "model.previous" => cycle_model(s, -1),
        "composer.focus.toggle" => {
            // Rune has no explicit blur primitive; the reversible approximation is
            // to make the composer the deterministic focus target.
            tx.focus("prompt", false);
            true
        }
        "editor.file.save" => {
            if !s.explorer_file_path.is_empty()
                && s.explorer_file_input.text != s.explorer_file_original
                && !s.explorer_file_saving
                && !s.explorer_file_truncated
            {
                crate::commands::send(crate::commands::ShellCommand::SaveExplorerFile);
                true
            } else {
                false
            }
        }
        "thread.copyId" => {
            if let Some(thread_id) = s.selected_thread.clone() {
                tx.copy(thread_id);
                true
            } else {
                false
            }
        }
        "thread.archive" => {
            if let Some(thread_id) = s.selected_thread.clone() {
                crate::commands::send(crate::commands::ShellCommand::ArchiveThread(thread_id));
                true
            } else {
                false
            }
        }
        "threadTab.close" => {
            if terminal_workspace_open(s) {
                close_terminal_workspace_view(s);
                return true;
            }
            if s.selected_thread.is_some() {
                s.reset_draft_workspace();
                s.selected_thread = None;
                s.messages.clear();
                s.composer_resume_target_available = false;
                true
            } else {
                false
            }
        }
        "chat.visible.next" => cycle_visible_thread(s, 1),
        "chat.visible.previous" => cycle_visible_thread(s, -1),
        "chat.attention.next" => {
            if let Some(visible_index) = visible_thread_indices(s)
                .iter()
                .position(|thread_index| s.threads[*thread_index].needs_you)
            {
                select_thread_by_index(s, visible_index)
            } else {
                false
            }
        }
        _ => {
            if let Some(number) = command.strip_prefix("thread.jump.") {
                number
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .map(|index| select_thread_by_index(s, index))
                    .unwrap_or(false)
            } else {
                false
            }
        }
    }
}

fn dispatch_dynamic_keybinding(s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    if !s.keybindings_loaded || s.keybindings.is_empty() {
        return false;
    }
    let Some(command) = crate::keybindings::resolve_command_with_physical(
        &s.keybindings,
        ev,
        tx.physical_key(),
        &|name| keybinding_context(s, name),
    ) else {
        return false;
    };
    // Once a server-resolved binding matches, the chord is owned by the app
    // even when Rune cannot yet perform that command. This mirrors upstream's
    // preventDefault behavior and keeps unimplemented chords from leaking into
    // composers or terminal input.
    let _ = dispatch_keybinding_command(s, &command, tx);
    true
}

fn main() {
    if let Some(pos) = std::env::args().position(|a| a == "--snap") {
        let out_dir = std::env::args().nth(pos + 1).unwrap_or_else(|| "/tmp/synara-snap".to_string());
        let _ = std::fs::create_dir_all(&out_dir);
        let save = |name: &str, s: ShellState| {
            let dark = s.dark_theme;
            let smoothing = preferences::font_smoothing(&s);
            let width = if name == "inbox-narrow" { 660.0 } else { 1200.0 };
            let mut rt = rune::Runtime::new(s, view, (width, 800.0), rune::Env::new(dark, 2.0));
            for font in bundled_fonts() {
                rt.add_font(*font);
            }
            rt.set_font_smoothing(smoothing);
            rt.set_font_families(".AppleSystemUIFont", "ui-monospace");
            rt.frame(0.0);
            rt.frame(0.35);
            match rt.capture_subtree_pixels("kit-root") {
                Ok(px) => {
                    let (w, h) = px.size();
                    let rgba = px.rgba();
                    if let Some(img) = image::RgbaImage::from_raw(w, h, rgba) {
                        let path = format!("{out_dir}/{name}.png");
                        if let Err(e) = img.save(&path) {
                            eprintln!("save {path} failed: {e}");
                        } else {
                            println!("saved {path} ({w}x{h})");
                        }
                    }
                }
                Err(e) => eprintln!("capture {name} failed: {e}"),
            }
        };
        let base = |dark: bool| {
            let mut s = ShellState::default();
            s.dark_theme = dark;
            s.tour_step = -1;
            if std::env::var("OB_STEP").is_err() {
                // offline harness: surfaces render without the wizard unless it is
                // the step under test.
                s.onboarding_step = -1;
            }
            if let Ok(v) = std::env::var("OB_STEP") {
                s.onboarding_step = v.parse().unwrap_or(0);
                if s.onboarding_step == 7 {
                    s.import_scan = "found".to_string();
                    s.import_projects = vec![
                        ("k1".into(), "synara-web".into(), "~/repos/synara".into(), 12, true),
                        ("k2".into(), "rust-port".into(), "~/repos/Rust-Synara".into(), 4, true),
                        ("k3".into(), "backup-script".into(), "~/bin".into(), 2, false),
                    ];
                    s.import_sources = vec![
                        ("codex:default".into(), "codex".into(), "Codex".into(), 14, "~/.codex".into()),
                        ("claude:default".into(), "claudeAgent".into(), "Claude Code".into(), 6, "~/.claude".into()),
                    ];
                }
                if s.onboarding_step == 5 {
                    // offline harness: seed the pairing card as if a code were live so the
                    s.account_state = "signed-in".to_string();
                    // snapshot shows the QR layout rather than the backend error.
                    s.pair_status = "ready".to_string();
                    s.pair_code = "ABCD-EFGH".to_string();
                    s.pair_expires_ms = chrono::Utc::now().timestamp_millis() + 240_000;
                    s.pair_qr = crate::onboarding::qr_pixels(
                        "synara://connect#v=1&account=https%3A%2F%2Faccount.synara.example&code=ABCD-EFGH&fingerprint=aa11bb22cc33&expires=2099-01-01T00:00:00Z",
                    );
                }
            }
            s.models = vec![
                state::ModelOption { provider: "codex".into(), slug: "codex/gpt-5.3-codex".into(), name: "GPT-5.3 Codex".into() },
                state::ModelOption { provider: "claude".into(), slug: "claude/claude-sonnet-4-6".into(), name: "Claude Sonnet 4.6".into() },
                state::ModelOption { provider: "opencode".into(), slug: "opencode/deepseek-v4.1-flash".into(), name: "DeepSeek V4.1 Flash".into() },
                state::ModelOption { provider: "devin".into(), slug: "devin/swe-2.1".into(), name: "Devin SWE 2.1".into() },
            ];
            s.starred = vec![
                state::StarredModelPreset {
                    provider: "opencode".into(),
                    instance_id: "opencode".into(),
                    slug: "opencode/deepseek-v4.1-flash".into(),
                    effort: Some("medium".to_string()),
                    fast_mode: Some(false),
                    service_tier: None,
                    thinking: None,
                },
                state::StarredModelPreset {
                    provider: "claude".into(),
                    instance_id: "claude".into(),
                    slug: "claude/claude-sonnet-4-6".into(),
                    effort: Some("medium".to_string()),
                    fast_mode: Some(false),
                    service_tier: None,
                    thinking: None,
                },
            ];
            s.projects = vec![state::ProjectRow { id: "p1".into(), name: "Rust-Synara".into(), root: "/Users/devin/repos/Rust-Synara".into(), kind: "project".into(), ..Default::default() }];
            s.threads = vec![
                state::ThreadRow { id: "t1".into(), title: "Frontend 1:1 parity".into(), project_id: "p1".into(), preview: "All surfaces aligned".into(), needs_you: false, needs_reason: String::new(), turn_status: "running".into(), time_display: "2m".into(), provider: "opencode".into(), pinned: false, has_worktree: true, has_fork: false, has_handoff: false, has_pr: true, ..Default::default() },
                state::ThreadRow { id: "t2".into(), title: "Benchmark ANSI cache".into(), project_id: "p1".into(), preview: "166 ns warm hit".into(), needs_you: false, needs_reason: String::new(), turn_status: "completed".into(), time_display: "14m".into(), provider: "claude".into(), pinned: false, has_worktree: false, has_fork: true, has_handoff: false, has_pr: false, ..Default::default() },
            ];
            s
        };
        for (name, dark) in [("empty-dark", true), ("empty-light", false)] {
            let mut empty = base(dark);
            empty.projects.clear();
            empty.threads.clear();
            save(name, empty);
        }
        let mut inbox = base(true);
        inbox.surface = "inbox".into();
        inbox.threads.clear();
        save("inbox-empty", inbox);
        let mut appearance = base(true);
        appearance.surface = "settings".into();
        appearance.settings_section = "appearance".into();
        save("appearance", appearance);
        for name in ["dock", "env", "mates-signed-out", "inbox-narrow", "hubs-dark"] {
            let mut st = base(true);
            st.projects.clear();
            st.threads.clear();
            match name {
                "dock" => st.dock_chooser_open = true,
                "env" => st.env_panel_open = true,
                "inbox-narrow" => st.surface = "inbox".into(),
                "hubs-dark" => st.surface = "hubs".into(),
                _ => {
                    st.surface = "synbot".into();
                    st.account_state = "signed-out".into();
                }
            }
            save(name, st);
        }
        save("home-dark", base(true));
        save("home-light", base(false));
        let mut s_thread = base(true);
        s_thread.selected_thread = Some("t1".into());
        s_thread.messages = vec![
            state::MessageRow { role: "user".into(), body: "Bring the Rune shell to 1:1 parity with Electron including motion and animations.".into(), created_at: "2026-12-07T21:55:00Z".into() },
            state::MessageRow { role: "assistant".into(), body: "First I'll look at the project structure to see what we're working with.".into(), created_at: "2026-12-07T21:55:10Z".into() },
            state::MessageRow { role: "assistant".into(), body: "Now I'll apply the visual fixes and push.".into(), created_at: "2026-12-07T21:55:25Z".into() },
            state::MessageRow { role: "assistant".into(), body: if std::env::var("SNAP_TOOLS_DEBUG").is_ok() { "Done.".to_string() } else { "## Parity pass complete\n\nWired the upstream motion tokens and upgraded the composer. The remaining gaps:\n\n- provider detection for **Pi** and *Antigravity*\n- transcript streaming states\n\n> Keep the chat column at 736px and never shrink it.\n\n```rust\nfn chat_margin() -> f32 {\n    0.65 * 16.0 // upstream .chat-markdown rhythm\n}\n```\n\n1. Tour popover anchored\n2. Composer auto-grow\n\nRoot of `apps/server` (`@synara/cli`):\n\n| Type | Entries |\n| --- | --- |\n| **Source** | `src/`, `scripts/`, `integration/`, `perf/` |\n| **Config** | `package.json`, `tsconfig.json`, `vitest.config.ts` |\n| **Build artifacts** | `dist/`, `node_modules/`, `.turbo/` |\n\nDone with `cargo check` clean.".to_string() }, created_at: "2026-12-07T21:56:00Z".into() },
        ];
        s_thread.tools = if std::env::var("SNAP_SHORT").is_ok() { vec![] } else { vec![
            state::ToolRow { activity_kind: "command_execution".into(), turn_id: String::new(), sequence: None, tool_call_id: "tc1".into(), tool_name: "shell".into(), label: String::new(), command: "cargo check --manifest-path rust/shell/Cargo.toml".into(), output: "\u{1b}[35mdrwxr-xr-x\u{1b}[0m  \u{1b}[34m4096\u{1b}[0m Dec  7 21:55 \u{1b}[32msrc\u{1b}[0m/\n\u{1b}[35m-rw-r--r--\u{1b}[0m  \u{1b}[34m1240\u{1b}[0m Dec  7 21:50 Cargo.toml\n    Finished `dev` profile [unoptimized] target(s) in 4.20s".into(), status: "completed".into(), created_at: "2026-12-07T21:55:15Z".into() },
            state::ToolRow { activity_kind: "command_execution".into(), turn_id: String::new(), sequence: None, tool_call_id: "tc2".into(), tool_name: "file_read".into(), label: String::new(), command: "cat src/visuals.rs".into(), output: String::new(), status: "completed".into(), created_at: "2026-12-07T21:55:18Z".into() },
            state::ToolRow { activity_kind: "command_execution".into(), turn_id: String::new(), sequence: None, tool_call_id: "tc3".into(), tool_name: "shell".into(), label: String::new(), command: "git push origin Rune".into(), output: String::new(), status: "inProgress".into(), created_at: "2026-12-07T21:55:34Z".into() },
            state::ToolRow { activity_kind: "command_execution".into(), turn_id: String::new(), sequence: None, tool_call_id: "tc4".into(), tool_name: "file_read".into(), label: String::new(), command: "cat src/main.rs".into(), output: String::new(), status: "completed".into(), created_at: "2026-12-07T21:55:36Z".into() },
            state::ToolRow { activity_kind: "command_execution".into(), turn_id: String::new(), sequence: None, tool_call_id: "tc5".into(), tool_name: "edit".into(), label: "src/visuals.rs".into(), command: String::new(), output: "+42 -7".into(), status: "completed".into(), created_at: "2026-12-07T21:55:38Z".into() },
            state::ToolRow { activity_kind: "command_execution".into(), turn_id: String::new(), sequence: None, tool_call_id: "tc6".into(), tool_name: "shell".into(), label: String::new(), command: "cargo test -q".into(), output: String::new(), status: "failed".into(), created_at: "2026-12-07T21:55:40Z".into() },
        ] };
        s_thread.working = true;
        s_thread.expanded_tool = Some("tc1".into());
        s_thread.expanded_group = Some("tg-0".into());
        s_thread.model_explicit = true;
        s_thread.model_slug = "opencode/deepseek-v4.1-flash".into();
        s_thread.model_name = "DeepSeek V4.1 Flash".into();
        save("thread-dark", s_thread);
        let mut s_picker = base(true);
        s_picker.picker_open = true;
        s_picker.picker_tab = "starred".into();
        s_picker.model_explicit = true;
        s_picker.model_slug = "opencode/deepseek-v4.1-flash".into();
        s_picker.model_name = "DeepSeek V4.1 Flash".into();
        save("picker-dark", s_picker);
        for surf in ["inbox", "tasks", "codereview", "automations", "synbot", "design", "settings"] {
            let mut st = base(true);
            st.surface = surf.into();
            if surf == "inbox" {
                // populated recap matching the reference capture: 1 prompt / 1 chat /
                // devin model / ~16s agents, 24.9k tokens today, 23.7k yesterday
                st.recap_today_prompts = 1;
                st.recap_today_tokens = 24900;
                st.recap_chats = 1;
                st.recap_top_model = "devin/swe-2.1".into();
                st.recap_model_tokens = 24900;
                st.recap_model_turns = 1;
                st.recap_agent_ms = 16_000;
                st.recap_total_tokens = 24900;
                st.recap_cache_tokens = 4300;
                st.recap_yesterday_prompts = 4;
                st.recap_yesterday_tokens = 23700;
                st.recap_hour_tokens = vec![0, 0, 0, 0, 0, 0, 0, 0, 24900, 0, 0, 0];
                st.recap_hour_prompts = vec![0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0];
                st.quota_title = "Left on Devin, daily".into();
                st.quota_value = "100%".into();
                st.quota_detail = "Resets in 17h 19m".into();
            }
            save(&format!("{surf}-dark"), st);
        }
        let mut s_menu = base(true);
        s_menu.sidebar_surface_menu_open = true;
        save("surface-menu-dark", s_menu);
        let mut s_alto = base(true);
        s_alto.surface = "settings".into();
        s_alto.settings_section = "alto".into();
        save("settings-alto-dark", s_alto);
        let mut s_design_ed = base(true);
        s_design_ed.surface = "design".into();
        s_design_ed.canvas.unlocked_local = true;
        save("design-editor-dark", s_design_ed);
        return;
    }

    if std::env::args().any(|a| a == "--probe") {
        let mut s = ShellState::default();
        s.surface = "chat".into();
        s.selected_thread = Some("t1".into());
        s.messages = vec![
            state::MessageRow { role: "user".into(), body: "this is a fairly long user message that should definitely wrap inside the bubble instead of overflowing past the right edge of the window like before".into(), created_at: "2026-12-07T00:00:00Z".into() },
            state::MessageRow { role: "assistant".into(), body: "answer text".into(), created_at: "2026-12-07T00:01:00Z".into() },
        ];
        s.working = true;
        let mut rt = rune::Runtime::new(s, view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        for key in ["root","body","right-of-rail","below-tabs","content-card","main","transcript","transcript-column","transcript-list","composer-wrap","composer-column","composer-surface","msg-0-bubble","statusbar-empty"] {
            println!("{key}: {:?}", rt.presented(key).map(|p| p.0));
        }
        return;
    }

    let fonts = bundled_fonts();
    let init_state = || {
        let mut s = ShellState::default();
        apply_startup_theme(&mut s);
        apply_startup_appearance(&mut s);
        s.terminal_workspaces = load_terminal_workspaces();
        if std::env::var("SYNARA_DEMO_SPLIT").as_deref() == Ok("1") {
            s.dark_theme = true;
            s.status = "connected".into();
            s.tour_step = -1;
            s.surface = "chat".into();
            s.projects = vec![state::ProjectRow {
                id: "p1".into(),
                name: "synara".into(),
                root: "/Users/devin/repos/Rust-Synara".into(),
                kind: "project".into(),
                ..Default::default()
            }];
            s.threads = vec![
                state::ThreadRow {
                    id: "t1".into(),
                    title: "Implement global /goal across providers".into(),
                    project_id: "p1".into(),
                    preview: "Goal loop wired on Claude, Codex, Devin".into(),
                    needs_you: false,
                    needs_reason: String::new(),
                    turn_status: "completed".into(),
                    time_display: "12m".into(),
                    provider: "claude".into(),
                    pinned: true,
                    has_worktree: false,
                    has_fork: false,
                    has_handoff: false,
                    has_pr: true,
                    ..Default::default()
                },
                state::ThreadRow {
                    id: "t2".into(),
                    title: "Evaluate Codex CLI /goal".into(),
                    project_id: "p1".into(),
                    preview: "Native vibrancy + frosted popover parity".into(),
                    needs_you: false,
                    needs_reason: String::new(),
                    turn_status: "completed".into(),
                    time_display: "2m".into(),
                    provider: "codex".into(),
                    pinned: false,
                    has_worktree: true,
                    has_fork: false,
                    has_handoff: false,
                    has_pr: false,
                    ..Default::default()
                },
                state::ThreadRow {
                    id: "t3".into(),
                    title: "Transcript tail-windowing O(1)".into(),
                    project_id: "p1".into(),
                    preview: "2,000 messages in 18.5 ms".into(),
                    needs_you: false,
                    needs_reason: String::new(),
                    turn_status: "completed".into(),
                    time_display: "1h".into(),
                    provider: "opencode".into(),
                    pinned: false,
                    has_worktree: false,
                    has_fork: true,
                    has_handoff: false,
                    has_pr: false,
                    ..Default::default()
                },
            ];
            s.selected_thread = Some("t2".into());
            s.messages = vec![
                state::MessageRow {
                    role: "user".into(),
                    body: "so this will be part of the synara mcp right? so a model can understand when to activate on its own right?".into(),
                    created_at: "2026-12-08T01:40:00Z".into(),
                },
                state::MessageRow {
                    role: "assistant".into(),
                    body: "The scope extension is queued on the Codex thread (it'll pick it up when the current turn finishes, so it can fold it in rather than redo work). Summary of what changed:\n\n• New requirement 8: a synara_set_thread_goal MCP tool in the agent gateway, modeled on the existing thread-scoped tools (synara_set_thread_title pattern), defaulting to the caller's own thread, with clear-via-null and the char-limit validation. Goal readability rides on the existing thread-read surface rather than a new get tool.\n• Same write path as the slash command (thread.meta.update) — one code path, no parallel logic.\n• The guardrail you and Codex both care about: the tool description explicitly forbids inferring goals — a model may only set one when the user explicitly expresses an objective (\"keep working until X\") or when a thread was created specifically to pursue one. That's lifted directly from Codex's own create_goal guardrail.\n\nSo the end state answers your question: yes, it'll be part of the Synara MCP, and a model can activate it from natural language — but \"on its own\" is bounded to recognizing an explicitly stated goal, never inventing one. If you later want fully self-directed goal setting, that's a single-sentence change to the tool description.".into(),
                    created_at: "2026-12-08T01:41:00Z".into(),
                },
            ];
            s.prompt = rune::TextEdit::new("/");
            s.dock_panes = vec!["device".into()];
            s.dock_active = "device".into();
        }
        if let Ok(surf) = std::env::var("SYNARA_START_SURFACE") {
            if !surf.is_empty() {
                s.surface = surf;
                s.tour_step = -1;
            }
        }
        if let Ok(sec) = std::env::var("SYNARA_START_SECTION") {
            if !sec.is_empty() {
                s.settings_section = sec;
            }
        }
        if let Ok(dock) = std::env::var("SYNARA_OPEN_DOCK") {
            if !dock.is_empty() {
                if !s.dock_panes.iter().any(|p| p == &dock) {
                    s.dock_panes.push(dock.clone());
                }
                s.dock_active = dock;
                s.tour_step = -1;
            }
        }
        if std::env::var("SYNARA_NO_TOUR").as_deref() == Ok("1") {
            s.tour_step = -1;
            if s.projects.is_empty() {
                s.projects = vec![state::ProjectRow {
                    id: "p1".into(),
                    name: "synara".into(),
                    root: "/Users/devin/repos/Rust-Synara".into(),
                    kind: "project".into(),
                    ..Default::default()
                }];
            }
        }
        s
    };
    let spec = AppSpec::<ShellState> {
        scenes: &[("default", |_| {})],
        // upstream fonts: the UI renders in the platform system face (SF on macOS);
        // display elements (wordmark, panel titles, empty-state titles) use Cal Sans.
        fonts,
        families: (".AppleSystemUIFont", "ui-monospace"),
        poll: Some(shell_poll),
        ..AppSpec::new("Synara", (1320.0, 820.0), init_state, view)
    };
    fn app_keys(s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if s.canvas_library.naming.is_some() {
            if ev.key == rune::Key::Escape {
                if !s.canvas_library.close_menu() {
                    close_space_creator(s);
                }
                return true;
            }
            return false;
        }
        if ev.key == rune::Key::Escape && s.canvas_library.dismiss_actions() {
            return true;
        }
        if s.surface == "design" && s.canvas_library.visible
            && !s.picker_open && !s.feedback_open && !s.sidebar_palette_open
            && tx.focused() != Some("dc-search") && (ev.mods.logo || ev.mods.ctrl)
            && matches!(ev.key, rune::Key::Down | rune::Key::Up)
        {
            if ev.key == rune::Key::Down {
                tx.scroll_to_bottom_instant("dc-library");
            } else {
                tx.scroll_to("dc-library", 0., 0.);
            }
            return true;
        }
        if s.interactions.visible(s) && tx.focused().is_some_and(|id| id.starts_with("question-input-")) {
            return false;
        }
        if design_canvas::chrome::editor_visible(s) && ev.key == rune::Key::Escape && s.canvas.menu.take().is_some() {
            return true;
        }
        if design_canvas::chrome::active(s) && ev.is_command('d') && ev.mods.shift
            && !matches!(tx.focused(), Some("prompt" | "dc-edit")) && !s.picker_open && !s.feedback_open && !s.sidebar_palette_open {
            s.canvas.menu = None;
            s.canvas_library.show(canvas_library::Section::Recent);
            return true;
        }
        if design_canvas::chrome::editor_visible(s)
            && (s.canvas.unlocked_local || s.billing_access == "granted")
            && !s.picker_open && !s.feedback_open && !s.sidebar_palette_open
            && !matches!(tx.focused(), Some("prompt" | "dc-edit")) && s.canvas.handle_key(ev, tx)
        {
            return true;
        }
        if s.feedback_open {
            let bare = !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt;
            if ev.key == rune::Key::Escape && bare && !ev.mods.shift {
                close_feedback_dialog(s);
                return true;
            }
            return false;
        }
        if s.archive_project_confirm.is_some() {
            let bare = !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt;
            if ev.key == rune::Key::Escape && bare && !ev.mods.shift {
                cancel_project_bulk_archive(s);
                return true;
            }
            if ev.key == rune::Key::Tab && bare {
                return false;
            }
            let focused_key = tx.focused().unwrap_or("");
            let on_button = matches!(
                focused_key,
                "archive-project-confirm-cancel" | "archive-project-confirm-submit"
            );
            let activates = ev.key == rune::Key::Enter
                || matches!(&ev.key, rune::Key::Text(text) if text == " ");
            if bare && !ev.mods.shift && activates && on_button {
                return false;
            }
            if ev.key == rune::Key::Enter && bare && !ev.mods.shift {
                if let Some(command) = take_project_bulk_archive_command(s) {
                    crate::commands::send(command);
                }
                return true;
            }
            return true;
        }
        if s.settings_restore_confirm {
            let bare = !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt;
            if ev.key == rune::Key::Escape && bare && !ev.mods.shift {
                s.settings_restore_confirm = false;
                s.settings_restore_focus_pending = false;
                return true;
            }
            if ev.key == rune::Key::Tab && bare {
                return false;
            }
            let focused_key = tx.focused().unwrap_or("");
            let on_button = matches!(focused_key, "settings-restore-cancel" | "settings-restore-confirm");
            let activates = ev.key == rune::Key::Enter
                || matches!(&ev.key, rune::Key::Text(text) if text == " ");
            if bare && !ev.mods.shift && activates && on_button {
                return false;
            }
            if ev.key == rune::Key::Enter && bare && !ev.mods.shift {
                restore_default_settings(s, tx);
                return true;
            }
            return true;
        }
        if s.shortcut_reset_all_confirm {
            let bare = !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt;
            if ev.key == rune::Key::Escape && bare && !ev.mods.shift {
                s.shortcut_reset_all_confirm = false;
                s.shortcut_reset_focus_pending = false;
                return true;
            }
            if ev.key == rune::Key::Tab && bare {
                return false;
            }
            let focused_key = tx.focused().unwrap_or("");
            let on_button = matches!(focused_key, "shortcut-reset-cancel" | "shortcut-reset-confirm");
            let activates = ev.key == rune::Key::Enter
                || matches!(&ev.key, rune::Key::Text(text) if text == " ");
            if bare && !ev.mods.shift && activates && on_button {
                return false;
            }
            if ev.key == rune::Key::Enter && bare && !ev.mods.shift {
                s.shortcut_reset_all_confirm = false;
                s.shortcut_reset_focus_pending = false;
                crate::commands::send(crate::commands::ShellCommand::EditKeybindings(vec![
                    serde_json::json!({ "type": "reset" }),
                ]));
                return true;
            }
            return true;
        }
        if s.shortcut_recorder.is_some() {
            let bare = !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt;
            // Escape and Tab keep their dialog behavior; Enter/Space on a
            // focused button press that button instead of being recorded.
            if ev.key == rune::Key::Escape && bare && !ev.mods.shift {
                let reset_was_confirming = s
                    .shortcut_recorder
                    .as_ref()
                    .map(|recorder| recorder.reset_confirm)
                    .unwrap_or(false);
                if reset_was_confirming {
                    if let Some(recorder) = &mut s.shortcut_recorder {
                        recorder.reset_confirm = false;
                    }
                } else {
                    s.shortcut_recorder = None;
                }
                return true;
            }
            if ev.key == rune::Key::Tab && bare {
                return false;
            }
            let focused_key = tx.focused().unwrap_or("");
            let on_button = matches!(
                focused_key,
                "shortcut-recorder-reset" | "shortcut-recorder-cancel" | "shortcut-recorder-save"
            );
            let activates = ev.key == rune::Key::Enter
                || matches!(&ev.key, rune::Key::Text(text) if text == " ");
            if bare && !ev.mods.shift && activates && on_button {
                return false;
            }
            if tx.key_repeat() {
                return true;
            }
            if ev.key == rune::Key::Enter && bare && !ev.mods.shift {
                return submit_shortcut_recorder(s);
            }
            if matches!(ev.key, rune::Key::Modifier { .. }) {
                return true;
            }

            let shortcut = crate::keybindings::shortcut_from_event_with_physical(ev, tx.physical_key());
            if let Some(recorder) = &mut s.shortcut_recorder {
                recorder.captured_since_modifiers = true;
                recorder.unsupported_key = shortcut.is_none();
                recorder.reset_confirm = false;
                if let Some(shortcut) = shortcut {
                    recorder.typed_character =
                        crate::keybindings::typed_character_from_event(ev, &shortcut);
                    recorder.recorded = Some(shortcut);
                    recorder.error.clear();
                    recorder.pressed_until = Some(
                        std::time::Instant::now() + std::time::Duration::from_millis(90),
                    );
                    tx.wake_after(std::time::Duration::from_millis(90));
                }
            }
            return true;
        }
        // upstream app-level equivalents: Esc dismisses popovers/dialogs,
        // picker Tab/⌘1-9 shortcuts, new thread, close tab, settings toggle.
        let physical_key = tx.physical_key();
        let primary_chord = |key: char, shift: bool, alt: bool| {
            // Windows keeps Ctrl+Alt chords as text input because that pair is
            // also AltGr; `cmd` can therefore be false even though Ctrl is the
            // upstream `mod` key for this shortcut.
            let primary = ev.mods.cmd || (!cfg!(target_os = "macos") && ev.mods.ctrl);
            let key_matches = match &ev.key {
                rune::Key::Command(pressed) => *pressed == key,
                rune::Key::Text(text) => {
                    primary && text.len() == 1 && text.eq_ignore_ascii_case(&key.to_string())
                }
                _ => false,
            } || (primary
                && physical_key
                    .and_then(crate::keybindings::shortcut_key_from_physical_key)
                    .is_some_and(|pressed| pressed.eq_ignore_ascii_case(&key.to_string())));
            key_matches && ev.mods.shift == shift && ev.mods.alt == alt
        };
        let terminal_chord_blocked = s.terminal_input.focused || s.workspace_terminal_input.focused;
        let use_fallback_keybindings = !s.keybindings_loaded;
        if is_settings_menu_accelerator(ev) {
            open_settings_surface(s);
            return true;
        }
        if dispatch_dynamic_keybinding(s, ev, tx) {
            return true;
        }
        if use_fallback_keybindings && !terminal_chord_blocked {
            if primary_chord('e', true, false) {
                return dispatch_keybinding_command(s, "traitsPicker.toggle", tx);
            }
            if ev.key == rune::Key::Tab && ev.mods.shift && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt
                && keybinding_context(s, "composerFocus")
            {
                return dispatch_keybinding_command(s, "model.effort.next", tx);
            }
        }
        if use_fallback_keybindings && primary_chord('j', false, false) {
            toggle_terminal_workspace(s);
            if terminal_workspace_terminal_tab_active(s) {
                tx.focus("workspace-terminal-input", false);
            }
            return true;
        }
        if use_fallback_keybindings && primary_chord('j', true, false) {
            open_terminal_workspace(s, true);
            tx.focus("workspace-terminal-input", false);
            return true;
        }
        if use_fallback_keybindings && primary_chord('1', false, false) && terminal_workspace_open(s) {
            set_terminal_workspace_tab(s, "terminal");
            tx.focus("workspace-terminal-input", false);
            return true;
        }
        if use_fallback_keybindings && primary_chord('2', false, false) && terminal_workspace_open(s) {
            set_terminal_workspace_tab(s, "chat");
            tx.focus("prompt", false);
            return true;
        }
        if use_fallback_keybindings && !terminal_chord_blocked {
            if primary_chord('b', false, false) {
                s.sidebar_hidden = !s.sidebar_hidden;
                return true;
            }
            if primary_chord('o', true, false) {
                crate::commands::open_project_folder_dialog(tx);
                return true;
            }
            if primary_chord('b', true, false) {
                toggle_dock_pane(s, "browser");
                return true;
            }
            if primary_chord('s', false, true) {
                toggle_dock_pane(s, "sidechat");
                return true;
            }
            if primary_chord('t', true, false) {
                if let Some(project_id) = terminal_thread_target_project(s) {
                    s.surface = "chat".into();
                    crate::commands::send(crate::commands::ShellCommand::NewTerminalThread(project_id));
                }
                return true;
            }
            if primary_chord('k', false, false) {
                if s.sidebar_palette_open {
                    close_sidebar_palette(s);
                } else {
                    open_sidebar_palette(s);
                    tx.focus("sidebar-palette-input", false);
                }
                return true;
            }
            if primary_chord('u', false, true) {
                if s.surface == "inbox" {
                    s.surface = "chat".into();
                } else {
                    s.surface = "inbox".into();
                    crate::commands::send(crate::commands::ShellCommand::FetchRecap);
                }
                return true;
            }
            if primary_chord('n', false, true) {
                open_new_chat_landing(s);
                return true;
            }
        }
        if s.sidebar_palette_open && handle_palette_key(s, ev, tx) {
            return true;
        }
        if s.surface == "settings" && s.settings_section == "shortcuts" && s.shortcuts_search_input.focused {
            if ev.key == rune::Key::Escape {
                s.shortcuts_search_input = rune::TextEdit::default();
                return true;
            }
        }
        if s.surface == "settings" && s.settings_search_input.focused {
            if ev.key == rune::Key::Enter {
                if let Some(entry) = ranked_settings_search_entries(s.settings_search_input.text.trim())
                    .into_iter()
                    .find(|entry| settings_search_entry_is_visible(s, entry))
                {
                    select_settings_search_result(s, tx, &entry);
                }
                return true;
            }
            if ev.key == rune::Key::Escape && !s.settings_search_input.text.is_empty() {
                s.settings_search_input = rune::TextEdit::default();
                return true;
            }
        }
        if s.onboarding_step >= 0 && ev.key == rune::Key::Enter {
            crate::onboarding::primary_advance(s);
            return true;
        }
        if ev.key == rune::Key::Escape {
            let mut closed = false;
            if s.picker_open { picker::close_picker(s); return true; }
            if s.env_panel_open { s.env_panel_open = false; closed = true; }
            if s.help_menu_open { s.help_menu_open = false; closed = true; }
            if s.more_menu_open { s.more_menu_open = false; closed = true; }
            if s.sidebar_surface_menu_open { s.sidebar_surface_menu_open = false; closed = true; }
            if s.sidebar_palette_open { close_sidebar_palette(s); closed = true; }
            if s.sidebar_search_open { s.sidebar_search_open = false; closed = true; }
            if s.runtime_menu_open { s.runtime_menu_open = false; closed = true; }
            if s.general.menu.take().is_some() { closed = true; }
            if s.default_account_menu_open { s.default_account_menu_open = false; closed = true; }
            if s.custom_model_provider_menu_open { s.custom_model_provider_menu_open = false; closed = true; }
            if s.extras_menu_open { s.extras_menu_open = false; closed = true; }
            if s.account_popover_open { s.account_popover_open = false; closed = true; }
            if s.thread_menu.is_some() { s.thread_menu = None; closed = true; }
            if s.project_menu.is_some() { s.project_menu = None; s.project_menu_space_open = false; closed = true; }
            if s.archive_project_confirm.is_some() { cancel_project_bulk_archive(s); closed = true; }
            if s.rename_thread.is_some() { s.rename_thread = None; closed = true; }
            if s.compact_rail_open { s.compact_rail_open = false; closed = true; }
            if s.canvas_library.naming.is_some() || s.hub_form.open || s.space_creator_project.is_some() { close_space_creator(s); closed = true; }
            if s.project_run_dialog_project.is_some() { close_project_run_dialog(s); closed = true; }
            if s.automation_dialog_open { s.automation_dialog_open = false; closed = true; }
            if s.automation_delete_confirm.is_some() { s.automation_delete_confirm = None; closed = true; }
            if s.terminal_close_confirm.is_some() { s.terminal_close_confirm = None; closed = true; }
            if s.settings_restore_confirm { s.settings_restore_confirm = false; s.settings_restore_focus_pending = false; closed = true; }
            if s.shortcut_reset_all_confirm { s.shortcut_reset_all_confirm = false; s.shortcut_reset_focus_pending = false; closed = true; }
            if s.cr_sort_menu_open { s.cr_sort_menu_open = false; closed = true; }
            if s.cr_filter_menu_open { s.cr_filter_menu_open = false; closed = true; }
            if s.cr_merge_menu_open { s.cr_merge_menu_open = false; closed = true; }
            if s.cr_detail_menu_open { s.cr_detail_menu_open = false; closed = true; }
            if s.cr_more_menu_open { s.cr_more_menu_open = false; closed = true; }
            if closed {
                return true;
            }
        }
        if s.picker_open && !s.picker_traits_only {
            if ev.key == rune::Key::Tab {
                let tabs = picker::provider_tabs(s);
                if !tabs.is_empty() {
                    let cur = tabs.iter().position(|t| t == &s.picker_tab).unwrap_or(0);
                    let next = if ev.mods.shift {
                        (cur + tabs.len() - 1) % tabs.len()
                    } else {
                        (cur + 1) % tabs.len()
                    };
                    s.picker_tab = tabs[next].clone();
                    crate::picker::reveal_active_tab(s, tx);
                    return true;
                }
            }
            for (idx, digit) in ('1'..='9').enumerate() {
                if ev.is_command(digit) {
                    let visible = picker::visible_models(s);
                    if let Some(row) = visible.get(idx).cloned() {
                        picker::select_row(s, &row);
                        return true;
                    }
                }
            }
        }
        if ev.is_command('v') && s.surface == "chat" {
            crate::commands::send(crate::commands::ShellCommand::PasteClipboardImage);
            return false;
        }
        if use_fallback_keybindings && ev.is_command('n') {
            crate::commands::send(crate::commands::ShellCommand::NewThread);
            return true;
        }
        if use_fallback_keybindings && ev.is_command('w') {
            if terminal_workspace_open(s) {
                close_terminal_workspace_view(s);
                return true;
            }
            if s.selected_thread.is_some() {
                s.reset_draft_workspace();
                s.selected_thread = None;
                s.messages.clear();
                s.composer_resume_target_available = false;
                return true;
            }
        }
        if use_fallback_keybindings && !terminal_chord_blocked && primary_chord('m', true, false) {
            s.picker_open = true;
            crate::picker::prepare_open(s);
            crate::picker::reveal_active_tab(s, tx);
            return true;
        }
        if ev.is_command(',') {
            s.surface = if s.surface == "settings" { "chat".into() } else { "settings".into() };
            return true;
        }
        false
    }
    let win_opts = rune::WindowOptions {
        transparent: true,
        borderless: cfg!(target_os = "windows"),
        ..Default::default()
    };
    // Match Electron desktopChrome.ts: CHAT_SURFACE_HEADER_HEIGHT_PX = 44,
    // MAC_TRAFFIC_LIGHT_INSET_X_PX = 16, y = 44 / 2 - 7 = 15 so traffic lights
    // and sidebar-toggle share the exact same vertical center (22px).
    let initial_state = init_state();
    let app = App::new(spec)
        .font_smoothing(preferences::font_smoothing(&initial_state))
        .chrome(rune::Chrome {
            full_size_content: true,
            traffic_lights: Some((16.0, 15.0)),
            drag_regions: false,
        })
        .window_options(win_opts)
        .color_scheme(match initial_state.theme_mode.as_str() {
            "light" => rune::ColorScheme::Light,
            "dark" => rune::ColorScheme::Dark,
            _ => rune::ColorScheme::System,
        })
        .prewarm_effects(rune::PrewarmEffects::BACKDROP_BLUR)
        .on_focus(|s: &mut ShellState, focused, tx| {
            s.window_focused = focused;
            if focused {
                let invalidated = state::invalidate_stale_project_discovery_on_focus(
                    s,
                    std::time::Instant::now(),
                );
                if invalidated {
                    tx.wake_after(std::time::Duration::ZERO);
                }
            }
            if focused && s.surface == "plugins" && s.plugins_tab != "mods" {
                crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
            }
            if focused && s.keybindings_loaded {
                crate::commands::send(crate::commands::ShellCommand::RefreshKeybindings);
            }
            crate::commands::sync_archive_cleanup_timers(s, tx.clock(), tx);
        })
        .on_visibility(|s: &mut ShellState, _visible, tx| {
            crate::commands::sync_archive_cleanup_timers(s, tx.clock(), tx);
        })
        .on_modifiers(|s: &mut ShellState, mods, _tx| {
            if let Some(recorder) = &mut s.shortcut_recorder {
                // A fresh modifier hold previews the next chord; once a key is
                // captured the recorded keycap stays up until the next hold.
                if !recorder_mods_have_any(recorder.held_modifiers) {
                    recorder.captured_since_modifiers = false;
                }
                recorder.held_modifiers = mods;
            }
        })
        .on_key_capture(app_keys);
    #[cfg(target_os = "windows")]
    let app = app.windows_window(rune::WindowsWindowOptions::default().undecorated_shadow(true));
    let handle = app.handle();
    let app = app.init(move || {
        if std::env::var("SYNARA_DEMO_SPLIT").as_deref() != Ok("1") {
            bridge::start(handle.clone());
        }
        commands::start_executor(handle.clone());
        start_terminal_cursor_blink(handle.clone());
        start_terminal_font_metric_watch(handle.clone());
        initial_state
    });
    rune::set_app_id("dev.synara.shell");
    #[cfg(target_os = "windows")]
    rune::set_app_icon_resource(1);
    rune::fast_exit(crate::backend::shutdown_managed_backend);
    app.run();
}
