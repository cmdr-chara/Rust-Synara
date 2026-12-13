#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

//! Synara desktop shell, rune port. Talks to the rust/app backend over the
//! native WS-RPC protocol; renders the workspace natively.

mod central_icons;
mod brand_icons;
mod provider_icons;
mod rail_icons;
mod logo;
mod composer;
mod design_canvas;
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

fn theme_mode_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("theme-mode")
}

fn load_theme_mode() -> String {
    let mode = std::fs::read_to_string(theme_mode_path())
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "system".to_string());
    match mode.as_str() {
        "light" | "dark" | "system" => mode,
        _ => "system".to_string(),
    }
}

fn save_theme_mode(mode: &str) {
    let path = theme_mode_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, mode);
}

fn appearance_settings_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("appearance-settings.json")
}

fn terminal_workspaces_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("terminal-workspaces.json")
}

fn normalize_terminal_workspace_state(workspace: &mut state::TerminalWorkspaceState) {
    if workspace.entry_point != "terminal" {
        workspace.entry_point = "chat".into();
    }
    if workspace.workspace_layout != "terminal-only" {
        workspace.workspace_layout = "both".into();
    }
    if workspace.workspace_active_tab != "chat" {
        workspace.workspace_active_tab = "terminal".into();
    }
    if workspace.terminal_ids.is_empty() {
        workspace.terminal_ids.push("default".into());
    }
    if !workspace.terminal_ids.iter().any(|id| id == &workspace.active_terminal_id) {
        workspace.active_terminal_id = workspace.terminal_ids[0].clone();
    }
    workspace
        .terminal_labels_by_id
        .retain(|id, _| workspace.terminal_ids.iter().any(|terminal_id| terminal_id == id));
    for (index, terminal_id) in workspace.terminal_ids.iter().enumerate() {
        workspace
            .terminal_labels_by_id
            .entry(terminal_id.clone())
            .or_insert_with(|| format!("Terminal {}", index + 1));
    }
}

fn load_terminal_workspaces() -> std::collections::HashMap<String, state::TerminalWorkspaceState> {
    let Ok(text) = std::fs::read_to_string(terminal_workspaces_path()) else {
        return std::collections::HashMap::new();
    };
    let Ok(mut workspaces) = serde_json::from_str::<
        std::collections::HashMap<String, state::TerminalWorkspaceState>,
    >(&text) else {
        return std::collections::HashMap::new();
    };
    workspaces.retain(|_, workspace| {
        normalize_terminal_workspace_state(workspace);
        workspace != &state::TerminalWorkspaceState::default()
    });
    workspaces
}

fn save_terminal_workspaces(
    workspaces: &std::collections::HashMap<String, state::TerminalWorkspaceState>,
) {
    let persisted: std::collections::HashMap<_, _> = workspaces
        .iter()
        .filter(|(_, workspace)| *workspace != &state::TerminalWorkspaceState::default())
        .collect();
    let path = terminal_workspaces_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if persisted.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(&persisted) {
        let _ = std::fs::write(path, json);
    }
}

fn persist_terminal_workspaces(s: &ShellState) {
    save_terminal_workspaces(&s.terminal_workspaces);
}

fn appearance_choice_index(value: Option<&str>, options: &[&str], fallback: usize) -> usize {
    value
        .and_then(|choice| options.iter().position(|option| *option == choice))
        .unwrap_or(fallback)
}

fn load_appearance_settings() -> (usize, usize, usize, u8, u16, String) {
    let Ok(text) = std::fs::read_to_string(appearance_settings_path()) else {
        return (1, 0, 0, 100, crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE, String::new());
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (1, 0, 0, 100, crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE, String::new());
    };
    let density = appearance_choice_index(
        value.get("uiDensity").and_then(serde_json::Value::as_str),
        &["compact", "comfortable", "spacious"],
        1,
    );
    let chat_width = appearance_choice_index(
        value.get("chatWidth").and_then(serde_json::Value::as_str),
        &["standard", "wide", "full"],
        0,
    );
    let backdrop_enabled = value
        .get("showAsciiBackground")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let backdrop = if backdrop_enabled {
        appearance_choice_index(
            value.get("emptyChatBackdropStyle").and_then(serde_json::Value::as_str),
            &["temple", "gradient"],
            0,
        )
    } else {
        2
    };
    let intensity = value
        .get("emptyChatBackdropIntensity")
        .and_then(serde_json::Value::as_f64)
        .map(|number| number.round().clamp(10.0, 100.0) as u8)
        .unwrap_or(100);
    let terminal_font_size = value
        .get("terminalFontSizePx")
        .and_then(serde_json::Value::as_u64)
        .and_then(|number| u16::try_from(number).ok())
        .map(|number| crate::terminal_emulator::normalize_terminal_font_size(Some(number)))
        .unwrap_or(crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE);
    let terminal_font_family = value
        .get("terminalFontFamily")
        .and_then(serde_json::Value::as_str)
        .map(crate::terminal_emulator::normalize_terminal_font_family)
        .unwrap_or_default();
    (density, chat_width, backdrop, intensity, terminal_font_size, terminal_font_family)
}

fn set_backdrop_intensity(s: &mut ShellState, value: f64, persist: bool) {
    let snapped = ((value / 5.0).round() * 5.0).clamp(10.0, 100.0);
    let next = snapped as u8;
    if s.appearance_bg_intensity != next {
        s.appearance_bg_intensity = next;
    }
    if persist {
        save_appearance_settings(s);
    }
}

fn save_appearance_settings(s: &ShellState) {
    let mut object = read_settings_file_object();
    object.insert(
        "uiDensity".to_string(),
        serde_json::json!(["compact", "comfortable", "spacious"][s.appearance_density.min(2)]),
    );
    object.insert(
        "chatWidth".to_string(),
        serde_json::json!(["standard", "wide", "full"][s.appearance_chat_width.min(2)]),
    );
    let backdrop_enabled = s.appearance_bg_style != 2;
    object.insert("showAsciiBackground".to_string(), serde_json::json!(backdrop_enabled));
    if backdrop_enabled || !object.contains_key("emptyChatBackdropStyle") {
        object.insert(
            "emptyChatBackdropStyle".to_string(),
            serde_json::json!(if s.appearance_bg_style == 1 { "gradient" } else { "temple" }),
        );
    }
    object.insert(
        "emptyChatBackdropIntensity".to_string(),
        serde_json::json!(s.appearance_bg_intensity),
    );
    object.insert(
        "terminalFontSizePx".to_string(),
        serde_json::json!(crate::terminal_emulator::normalize_terminal_font_size(Some(
            s.terminal_font_size_px,
        ))),
    );
    object.insert(
        "terminalFontFamily".to_string(),
        serde_json::json!(crate::terminal_emulator::normalize_terminal_font_family(
            &s.terminal_font_family_input.text,
        )),
    );
    write_settings_file_object(object);
}

fn apply_startup_appearance(s: &mut ShellState) {
    let (density, chat_width, backdrop, intensity, terminal_font_size, terminal_font_family) =
        load_appearance_settings();
    s.settings_toggles = load_settings_toggles();
    s.appearance_density = density;
    s.appearance_chat_width = chat_width;
    s.appearance_bg_style = backdrop;
    s.appearance_bg_intensity = intensity;
    s.terminal_font_size_px = terminal_font_size;
    s.terminal_font_size_input = TextEdit::new(terminal_font_size.to_string());
    s.terminal_font_family_input = TextEdit::new(terminal_font_family);
    let (default_provider, default_provider_instance_id) = load_new_chat_default();
    s.default_provider = default_provider;
    s.default_provider_instance_id = default_provider_instance_id;
    let (sticky_model_selections, sticky_active_instance_id) = load_sticky_model_selections();
    s.sticky_model_selections = sticky_model_selections;
    s.sticky_active_instance_id = sticky_active_instance_id;
    s.starred = load_starred_models();
}

fn startup_theme_mode() -> String {
    if let Ok(value) = std::env::var("SYNARA_FORCE_DARK") {
        return if value == "1" { "dark".to_string() } else { "light".to_string() };
    }
    load_theme_mode()
}

fn apply_startup_theme(s: &mut ShellState) {
    let theme_mode = startup_theme_mode();
    s.dark_theme = match theme_mode.as_str() {
        "light" => false,
        "dark" => true,
        _ => crate::system_dark_mode(),
    };
    s.theme_mode = theme_mode;
}

fn theme_mode_is_dark(mode: &str) -> bool {
    match mode {
        "light" => false,
        "dark" => true,
        _ => crate::system_dark_mode(),
    }
}

fn color_scheme_for_theme_mode(mode: &str) -> rune::ColorScheme {
    match mode {
        "light" => rune::ColorScheme::Light,
        "dark" => rune::ColorScheme::Dark,
        _ => rune::ColorScheme::System,
    }
}

fn assign_theme_mode(s: &mut ShellState, mode: &str) {
    if !matches!(mode, "system" | "light" | "dark") {
        return;
    }
    s.theme_mode = mode.to_string();
    s.dark_theme = theme_mode_is_dark(mode);
}

fn set_theme_mode_preference(s: &mut ShellState, tx: &mut rune::Tx, mode: &str) {
    if !matches!(mode, "system" | "light" | "dark") {
        return;
    }
    assign_theme_mode(s, mode);
    save_theme_mode(&s.theme_mode);
    tx.set_color_scheme(color_scheme_for_theme_mode(mode));
}

fn shortcut_any_customized(s: &ShellState) -> bool {
    s.keybindings_loaded
        && shortcut_catalog_rows().iter().any(|(command, _, _, _)| {
            !crate::keybindings::command_matches_defaults(
                &s.keybindings,
                &s.default_keybindings,
                command,
            )
        })
}

fn settings_restore_changed_labels(s: &ShellState) -> Vec<&'static str> {
    let mut labels = Vec::new();
    if s.theme_mode != "system" {
        labels.push("Theme");
    }
    if s.appearance_bg_style != 0 {
        labels.push("Empty chat background");
    }
    if s.appearance_bg_intensity != 100 {
        labels.push("Backdrop intensity");
    }
    if s.appearance_density != 1 {
        labels.push("UI density");
    }
    if s.appearance_chat_width != 0 {
        labels.push("Chat width");
    }
    if s.default_provider != DEFAULT_NEW_CHAT_PROVIDER || !s.default_provider_instance_id.is_empty() {
        labels.push("Agent and account");
    }
    if crate::terminal_emulator::normalize_terminal_font_size(Some(s.terminal_font_size_px))
        != crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE
    {
        labels.push("Terminal font size");
    }
    if !crate::terminal_emulator::normalize_terminal_font_family(&s.terminal_font_family_input.text)
        .is_empty()
    {
        labels.push("Terminal font");
    }
    let default_toggles = default_layout_toggles();
    let toggle_changed = |keys: &[&str]| {
        keys.iter().any(|key| {
            s.settings_toggles.get(*key).copied().unwrap_or(false)
                != default_toggles.get(*key).copied().unwrap_or(false)
        })
    };
    for (key, label) in [
        ("translucent-sidebar", "Translucent sidebar"),
        ("env-open-default", "Environment panel"),
        ("env-subagents", "Environment subagents"),
        ("env-usage", "Environment usage"),
        ("env-repository", "Environment repository"),
        ("env-pull-request", "Environment pull request"),
        ("env-editor", "Environment editor"),
        ("env-actions", "Environment actions"),
        ("env-recap", "Environment recap"),
        ("env-pinned-messages", "Environment pinned messages"),
        ("env-project-instructions", "Environment project instructions"),
        ("env-notepad", "Environment notepad"),
        ("topbar-thread-tabs", "Thread tabs"),
        ("topbar-handoff", "Header handoff"),
        ("topbar-project-actions", "Header actions"),
        ("chats-move-top", "Move sent messages to top"),
        ("layout-working-top", "Working and unread on top"),
        ("layout-sect-chats", "Chats section"),
        ("layout-sect-hubs", "Hubs section"),
        ("layout-sect-automation", "Automation runs"),
        ("notif-toast", "Activity toasts"),
        ("notif-desktop", "Desktop notifications"),
        ("notif-subagents", "Wait for subagents"),
        ("chats-stream", "Assistant output"),
        ("chats-fold", "Fold finished turns"),
        ("chats-effort-slider", "Effort slider"),
        ("chats-effort-bars", "Effort display"),
        ("chats-suggestions", "Show suggestions"),
        ("usage-rate-warnings", "Rate limit warnings"),
        ("trail-sound", "Message trail sound"),
        ("appsnap-sound", "AppSnap capture sound"),
        ("computer-preview", "Computer preview"),
        ("chats-diff-wrap", "Diff line wrapping"),
        ("chats-pr-colors", "Pull request diff colors"),
        ("chats-fork-upstreams", "Include fork upstreams"),
        ("chats-confirm-delete", "Delete confirmation"),
        ("chats-confirm-archive", "Archive confirmation"),
        ("chats-confirm-terminal", "Terminal close confirmation"),
        ("models-attribution", "Add Synara attribution"),
        ("usage-popovers", "Usage popovers"),
        ("usage-details-default", "Usage details"),
        ("usage-banked-resets", "Banked reset credits"),
        ("usage-credits-totals", "Usage credits and totals"),
        ("usage-sidebar-bottom", "Sidebar usage"),
        ("wt-delete-on-archive", "Delete worktree on archive"),
        ("wt-shared-checkout", "Shared local checkout"),
        ("archive-auto", "Archive completed threads"),
        ("privacy-error-reports", "Share error reports"),
        ("privacy-usage-stats", "Share usage statistics"),
        ("system-ui-font", "Use system UI font"),
        ("font-smoothing", "Font smoothing"),
    ] {
        if toggle_changed(&[key]) {
            labels.push(label);
        }
    }
    if toggle_changed(&[
        "usage-side-codex",
        "usage-side-claude",
        "usage-side-cursor",
        "usage-side-antigravity",
        "usage-side-grok",
        "usage-side-droid",
        "usage-side-opencode",
        "usage-side-pi",
        "usage-side-devin",
    ]) {
        labels.push("Sidebar usage accounts");
    }
    if !s.disabled_providers.is_empty() {
        labels.push("Provider activity");
    }
    labels
}

fn apply_default_settings_state(s: &mut ShellState) {
    s.theme_mode = "system".to_string();
    s.dark_theme = crate::system_dark_mode();
    s.appearance_density = 1;
    s.appearance_chat_width = 0;
    s.appearance_bg_style = 0;
    s.appearance_bg_intensity = 100;
    s.terminal_font_size_px = crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE;
    s.terminal_font_size_input = TextEdit::new(crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE.to_string());
    s.terminal_font_family_input = TextEdit::default();
    s.disabled_providers.clear();
    s.settings_toggles = default_layout_toggles();
    s.default_provider = DEFAULT_NEW_CHAT_PROVIDER.to_string();
    s.default_provider_instance_id.clear();
    s.default_account_menu_open = false;
    s.keybindings_file_error.clear();
    s.settings_restore_confirm = false;
    s.settings_restore_focus_pending = false;
}

fn restore_default_settings(s: &mut ShellState) {
    let had_disabled_providers = !s.disabled_providers.is_empty();
    let rollback_disabled_providers = s.disabled_providers.clone();
    apply_default_settings_state(s);
    save_theme_mode("system");
    save_appearance_settings(s);
    save_settings_toggles(&s.settings_toggles);
    save_new_chat_default(DEFAULT_NEW_CHAT_PROVIDER, "");
    if had_disabled_providers {
        save_disabled_providers(&s.disabled_providers);
        crate::commands::send(crate::commands::ShellCommand::ResetProviderEnablement(
            USER_PROVIDER_KINDS
                .iter()
                .map(|provider| provider.to_string())
                .collect(),
            rollback_disabled_providers,
        ));
    }
}

pub(crate) fn disabled_providers_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("disabled-providers.json")
}

pub(crate) fn load_disabled_providers() -> Vec<String> {
    std::fs::read_to_string(disabled_providers_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
        .unwrap_or_default()
}

pub(crate) fn save_disabled_providers(list: &[String]) {
    if let Ok(t) = serde_json::to_string(list) {
        let _ = std::fs::write(disabled_providers_path(), t);
    }
}

pub(crate) const USER_PROVIDER_KINDS: [&str; 11] = [
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "commandcode",
    "devin",
    "omp",
];

pub(crate) const DEFAULT_NEW_CHAT_PROVIDER: &str = "codex";

pub(crate) fn provider_display_name(provider: &str) -> &'static str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "droid" => "Droid",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "commandcode" => "Command Code",
        "devin" => "Devin",
        "omp" => "Oh My Pi",
        _ => "Provider",
    }
}

fn upsert_provider_account_option(
    options: &mut Vec<state::ProviderAccountOption>,
    option: state::ProviderAccountOption,
) {
    if let Some(existing) = options
        .iter_mut()
        .find(|existing| existing.instance_id == option.instance_id)
    {
        *existing = option;
    } else {
        options.push(option);
    }
}

fn fallback_provider_instance_label(instance_id: &str) -> String {
    let mut label = String::new();
    let mut word_start = true;
    let mut previous_lower = false;
    for ch in instance_id.chars() {
        if ch == '_' || ch == '-' {
            if !label.is_empty() && !label.ends_with(' ') {
                label.push(' ');
            }
            word_start = true;
            previous_lower = false;
            continue;
        }
        if ch.is_uppercase() && previous_lower && !label.ends_with(' ') {
            label.push(' ');
            word_start = true;
        }
        if word_start {
            label.extend(ch.to_uppercase());
            word_start = false;
        } else {
            label.push(ch);
        }
        previous_lower = ch.is_lowercase();
    }
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if label.is_empty() {
        instance_id.to_string()
    } else {
        label
    }
}

fn stable_slug_hash(value: &str) -> String {
    let mut hash = 0x811c9dc5u32;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x01000193);
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut encoded = Vec::new();
    let mut value = hash;
    while value > 0 {
        encoded.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    if encoded.is_empty() {
        encoded.push(b'0');
    }
    encoded.reverse();
    let encoded = String::from_utf8(encoded).unwrap_or_else(|_| "0".to_string());
    format!("{:0>7}", encoded)
}

fn slug_codex_account_id(account_id: &str) -> String {
    let mut slug = String::new();
    let mut last_separator = false;
    for ch in account_id.trim().chars() {
        let valid = ch.is_ascii_alphanumeric() || ch == '_' || ch == '-';
        if valid {
            slug.push(ch);
            last_separator = false;
        } else if !last_separator {
            slug.push('_');
            last_separator = true;
        }
    }
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "account".to_string()
    } else {
        slug.to_string()
    }
}

pub(crate) fn codex_account_instance_id(account_id: &str) -> String {
    const MAX_CHARS: usize = 64;
    const PREFIX: &str = "codex_";
    let normalized = account_id.trim();
    let slug = slug_codex_account_id(normalized);
    let raw = format!("{PREFIX}{slug}");
    if raw.len() <= MAX_CHARS && slug == normalized {
        return raw;
    }
    let hash = stable_slug_hash(normalized);
    let available = MAX_CHARS - PREFIX.len() - 1 - hash.len();
    let truncated = slug.chars().take(available).collect::<String>();
    format!("{PREFIX}{truncated}_{hash}")
}

pub(crate) fn resolve_selected_codex_account_id(settings: &serde_json::Value) -> String {
    let selected = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("selectedAccountId"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("default")
        .trim();
    if selected == "default" {
        return "default".to_string();
    }
    let mut seen = std::collections::HashSet::from(["default".to_string()]);
    if let Some(accounts) = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("accounts"))
        .and_then(serde_json::Value::as_array)
    {
        for account in accounts {
            let Some(id) = account.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let id = id.trim();
            if id.is_empty() || id.len() > 64 || !seen.insert(id.to_string()) {
                continue;
            }
            if id == selected {
                return id.to_string();
            }
        }
    }
    "default".to_string()
}

/// Upstream `getProviderInstanceOptions`, limited to the user-facing providers
/// Rune exposes. Default instances are implicit; server `providerInstances` and
/// Codex accounts layer on top of them.
pub(crate) fn derive_provider_account_options(
    settings: &serde_json::Value,
    disabled_providers: &[String],
) -> Vec<state::ProviderAccountOption> {
    let mut options = Vec::new();
    for provider in USER_PROVIDER_KINDS {
        let disabled = disabled_providers.iter().any(|entry| entry == provider);
        upsert_provider_account_option(
            &mut options,
            state::ProviderAccountOption {
                instance_id: provider.to_string(),
                provider: provider.to_string(),
                label: provider_display_name(provider).to_string(),
                enabled: !disabled,
                is_default: true,
                accent_color: String::new(),
            },
        );
    }

    if let Some(accounts) = settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("accounts"))
        .and_then(serde_json::Value::as_array)
    {
        let mut seen = std::collections::HashSet::from(["default".to_string()]);
        for account in accounts {
            let Some(id) = account.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let id = id.trim();
            if id.is_empty() || id.len() > 64 || !seen.insert(id.to_string()) {
                continue;
            }
            let label = account
                .get("label")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(id)
                .to_string();
            upsert_provider_account_option(
                &mut options,
                state::ProviderAccountOption {
                    instance_id: codex_account_instance_id(id),
                    provider: "codex".to_string(),
                    label,
                    enabled: !disabled_providers.iter().any(|entry| entry == "codex"),
                    is_default: false,
                    accent_color: account
                        .get("accentColor")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
            );
        }
    }

    if let Some(instances) = settings
        .get("providerInstances")
        .and_then(serde_json::Value::as_object)
    {
        for (instance_id, raw) in instances {
            let Some(driver) = raw.get("driver").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !USER_PROVIDER_KINDS.contains(&driver) || instance_id.trim().is_empty() {
                continue;
            }
            let is_default = instance_id == driver;
            let derived_label = options
                .iter()
                .find(|option| option.instance_id == *instance_id && option.provider == driver)
                .map(|option| option.label.clone());
            let label = raw
                .get("displayName")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .map(str::to_string)
                .or(derived_label)
                .unwrap_or_else(|| {
                    if is_default {
                        provider_display_name(driver).to_string()
                    } else {
                        fallback_provider_instance_label(instance_id)
                    }
                });
            let config_enabled = raw
                .get("config")
                .and_then(|config| config.get("enabled"))
                .and_then(serde_json::Value::as_bool)
                != Some(false);
            let enabled = raw.get("enabled").and_then(serde_json::Value::as_bool) != Some(false)
                && config_enabled
                && !disabled_providers.iter().any(|entry| entry == driver);
            upsert_provider_account_option(
                &mut options,
                state::ProviderAccountOption {
                    instance_id: instance_id.clone(),
                    provider: driver.to_string(),
                    label,
                    enabled,
                    is_default,
                    accent_color: raw
                        .get("accentColor")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|color| !color.is_empty())
                        .unwrap_or("")
                        .to_string(),
                },
            );
        }
    }

    options.sort_by(|left, right| {
        let left_order = USER_PROVIDER_KINDS
            .iter()
            .position(|provider| *provider == left.provider)
            .unwrap_or(USER_PROVIDER_KINDS.len());
        let right_order = USER_PROVIDER_KINDS
            .iter()
            .position(|provider| *provider == right.provider)
            .unwrap_or(USER_PROVIDER_KINDS.len());
        left_order
            .cmp(&right_order)
            .then_with(|| right.is_default.cmp(&left.is_default))
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
            .then_with(|| left.instance_id.cmp(&right.instance_id))
    });
    options
}

pub(crate) fn new_chat_account_options(s: &ShellState) -> Vec<state::ProviderAccountOption> {
    s.provider_account_options
        .iter()
        .filter(|account| account.enabled)
        .cloned()
        .collect()
}

pub(crate) fn resolve_new_chat_default_instance_id(s: &ShellState) -> Option<String> {
    let stored = s.default_provider_instance_id.trim();
    let requested = if !stored.is_empty() {
        Some(stored.to_string())
    } else if s.default_provider == "codex" {
        let selected = s.codex_selected_account_id.trim();
        if selected.is_empty() || selected == "default" {
            None
        } else {
            Some(codex_account_instance_id(selected))
        }
    } else {
        None
    }?;
    s.provider_account_options
        .iter()
        .find(|account| {
            account.instance_id == requested
                && account.provider == s.default_provider
                && account.enabled
        })
        .map(|account| account.instance_id.clone())
}

pub(crate) fn selected_new_chat_account(s: &ShellState) -> Option<state::ProviderAccountOption> {
    let selected_instance_id = resolve_new_chat_default_instance_id(s).or_else(|| {
        if s.default_provider_instance_id.trim().is_empty() {
            Some(s.default_provider.clone())
        } else {
            None
        }
    })?;
    s.provider_account_options
        .iter()
        .find(|account| {
            account.instance_id == selected_instance_id
                && account.provider == s.default_provider
                && account.enabled
        })
        .cloned()
}

pub(crate) fn new_chat_account_label(
    account: &state::ProviderAccountOption,
    options: &[state::ProviderAccountOption],
) -> String {
    let provider_label = provider_display_name(&account.provider);
    let provider_accounts = options
        .iter()
        .filter(|entry| entry.provider == account.provider && entry.enabled)
        .count();
    if account.is_default && provider_accounts == 1 {
        return provider_label.to_string();
    }
    if account
        .label
        .to_lowercase()
        .contains(&provider_label.to_lowercase())
    {
        account.label.clone()
    } else {
        format!("{provider_label} · {}", account.label)
    }
}

pub(crate) fn model_selection_instance_id_for_provider(s: &ShellState, provider: &str) -> String {
    if provider == s.default_provider {
        resolve_new_chat_default_instance_id(s).unwrap_or_else(|| provider.to_string())
    } else {
        provider.to_string()
    }
}

pub(crate) fn sticky_model_selection_for_new_chat(
    s: &ShellState,
) -> Option<state::StickyModelSelection> {
    if s.selected_thread.is_some() {
        return None;
    }
    let selection = s
        .sticky_model_selections
        .get(s.sticky_active_instance_id.trim())?
        .clone();
    if !USER_PROVIDER_KINDS.contains(&selection.provider.as_str())
        || !provider_enabled(s, &selection.provider)
    {
        return None;
    }
    if !s.provider_account_options.iter().any(|account| {
        account.instance_id == selection.instance_id
            && account.provider == selection.provider
            && account.enabled
    }) {
        return None;
    }
    Some(selection)
}

pub(crate) fn apply_sticky_model_selection(s: &mut ShellState) -> bool {
    let Some(selection) = sticky_model_selection_for_new_chat(s) else {
        if s.selected_thread.is_none() && !s.sticky_active_instance_id.trim().is_empty() {
            s.model_explicit = false;
        }
        return false;
    };
    let name = s
        .models
        .iter()
        .find(|model| model.provider == selection.provider && model.slug == selection.slug)
        .map(|model| model.name.clone())
        .unwrap_or_else(|| crate::composer::display_name(&selection.slug));
    s.model_slug = selection.slug;
    s.model_name = name;
    s.model_explicit = true;
    true
}

pub(crate) fn apply_default_or_available_model_selection(s: &mut ShellState) {
    let adaptive_default = (!s.model_explicit)
        .then(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .find(|model| model.provider == s.default_provider)
                .map(|model| (model.slug.clone(), model.name.clone()))
        })
        .flatten();
    if let Some((slug, name)) = adaptive_default {
        if s.model_slug != slug {
            s.model_slug = slug;
            s.model_name = name;
        }
        return;
    }
    let current_valid = s
        .models
        .iter()
        .any(|model| model.slug == s.model_slug && provider_enabled(s, &model.provider));
    if current_valid {
        return;
    }
    let selected = s
        .models
        .iter()
        .filter(|model| provider_enabled(s, &model.provider))
        .find(|model| model.slug == "deepseek/deepseek-v4.1-flash")
        .or_else(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .find(|model| model.provider == "commandcode" && model.slug.contains("flash"))
        })
        .or_else(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .find(|model| model.provider == "commandcode")
        })
        .or_else(|| {
            s.models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .next()
        })
        .map(|first| (first.slug.clone(), first.name.clone()));
    if let Some((slug, name)) = selected {
        s.model_slug = slug;
        s.model_name = name;
    }
}

pub(crate) fn model_selection_instance_id_for_model(
    s: &ShellState,
    provider: &str,
    slug: &str,
) -> String {
    if let Some(selection) = sticky_model_selection_for_new_chat(s) {
        if selection.provider == provider && selection.slug == slug {
            return selection.instance_id;
        }
    }
    model_selection_instance_id_for_provider(s, provider)
}

pub(crate) fn model_selection_instance_for_new_pick(s: &ShellState, provider: &str) -> String {
    sticky_model_selection_for_new_chat(s)
        .filter(|selection| selection.provider == provider)
        .map(|selection| selection.instance_id)
        .unwrap_or_else(|| model_selection_instance_id_for_provider(s, provider))
}

pub(crate) fn commit_model_selection_for_instance(
    s: &mut ShellState,
    provider: &str,
    instance_id: &str,
    slug: &str,
    display_name: &str,
) {
    s.model_explicit = true;
    s.model_slug = slug.to_string();
    s.model_name = display_name.to_string();
    if !USER_PROVIDER_KINDS.contains(&provider) || slug.trim().is_empty() {
        return;
    }
    let instance_id = if instance_id.trim().is_empty() {
        model_selection_instance_id_for_provider(s, provider)
    } else {
        instance_id.trim().to_string()
    };
    let key = instance_id.clone();
    s.sticky_model_selections.insert(
        key.clone(),
        state::StickyModelSelection {
            provider: provider.to_string(),
            instance_id,
            slug: slug.to_string(),
        },
    );
    s.sticky_active_instance_id = key;
    // Unit/headless tests share the developer home; the object serialization
    // tests cover persistence and the packaged app writes through this path.
    if !cfg!(test) {
        save_sticky_model_selections(s);
    }
}

pub(crate) fn commit_model_selection(
    s: &mut ShellState,
    provider: &str,
    slug: &str,
    display_name: &str,
) {
    let instance_id = model_selection_instance_for_new_pick(s, provider);
    commit_model_selection_for_instance(s, provider, &instance_id, slug, display_name);
}

pub(crate) fn starred_slot_matches(
    preset: &state::StarredModelPreset,
    provider: &str,
    instance_id: &str,
    slug: &str,
) -> bool {
    preset.provider == provider && preset.instance_id == instance_id && preset.slug == slug
}

pub(crate) fn starred_model_is_starred(
    s: &ShellState,
    provider: &str,
    instance_id: &str,
    slug: &str,
) -> bool {
    s.starred
        .iter()
        .any(|preset| starred_slot_matches(preset, provider, instance_id, slug))
}

pub(crate) fn toggle_starred_model_for_instance(
    s: &mut ShellState,
    provider: &str,
    instance_id: &str,
    slug: &str,
) {
    if !USER_PROVIDER_KINDS.contains(&provider) || slug.trim().is_empty() {
        return;
    }
    let instance_id = if instance_id.trim().is_empty() {
        model_selection_instance_for_new_pick(s, provider)
    } else {
        instance_id.trim().to_string()
    };
    if s
        .starred
        .iter()
        .any(|preset| starred_slot_matches(preset, provider, &instance_id, slug))
    {
        s.starred
            .retain(|preset| !starred_slot_matches(preset, provider, &instance_id, slug));
    } else {
        s.starred.push(state::StarredModelPreset {
            provider: provider.to_string(),
            instance_id,
            slug: slug.to_string(),
            effort: Some(s.effort.min(4)),
            fast_mode: Some(s.fast_mode),
        });
    }
    if !cfg!(test) {
        save_starred_models(s);
    }
}

#[cfg(test)]
pub(crate) fn toggle_starred_model(s: &mut ShellState, provider: &str, slug: &str) {
    let instance_id = model_selection_instance_for_new_pick(s, provider);
    toggle_starred_model_for_instance(s, provider, &instance_id, slug);
}

pub(crate) fn remove_starred_preset(s: &mut ShellState, index: usize) {
    if index < s.starred.len() {
        s.starred.remove(index);
        if !cfg!(test) {
            save_starred_models(s);
        }
    }
}

fn set_default_new_chat_account(s: &mut ShellState, provider: &str, instance_id: &str) {
    s.default_provider = provider.to_string();
    s.default_provider_instance_id = instance_id.to_string();
    save_new_chat_default(provider, instance_id);
    if !s.model_explicit {
        if let Some(model) = s
            .models
            .iter()
            .find(|model| model.provider == provider && provider_enabled(s, &model.provider))
        {
            s.model_slug = model.slug.clone();
            s.model_name = model.name.clone();
        }
    }
}

fn reset_default_new_chat_account(s: &mut ShellState) {
    set_default_new_chat_account(s, DEFAULT_NEW_CHAT_PROVIDER, "");
}

fn provider_enabled(s: &ShellState, provider: &str) -> bool {
    !s.disabled_providers.iter().any(|disabled| disabled == provider)
}

fn toggle_provider_in_disabled_list(disabled: &mut Vec<String>, provider: &str) {
    if disabled.iter().any(|entry| entry == provider) {
        disabled.retain(|entry| entry != provider);
    } else {
        disabled.push(provider.to_string());
    }
}

fn toggle_provider_enabled(s: &mut ShellState, provider: &str) {
    toggle_provider_in_disabled_list(&mut s.disabled_providers, provider);
    save_disabled_providers(&s.disabled_providers);
    crate::commands::send(crate::commands::ShellCommand::SetProviderEnabled(
        provider.to_string(),
        provider_enabled(s, provider),
    ));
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

mod state {
    use rune::TextEdit;
    use serde_json::Value;

    #[derive(Clone, Debug, Default)]
    pub struct BillingPlan {
        pub interval: String,
        pub amount_minor: i64,
        pub currency: String,
    }

    #[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    pub struct TerminalWorkspaceState {
        pub entry_point: String,
        pub terminal_open: bool,
        pub has_session: bool,
        pub workspace_layout: String,
        pub workspace_active_tab: String,
        pub terminal_ids: Vec<String>,
        pub terminal_labels_by_id: std::collections::HashMap<String, String>,
        pub active_terminal_id: String,
    }

    impl Default for TerminalWorkspaceState {
        fn default() -> Self {
            Self {
                entry_point: "chat".into(),
                terminal_open: false,
                has_session: false,
                workspace_layout: "both".into(),
                workspace_active_tab: "terminal".into(),
                terminal_ids: vec!["default".into()],
                terminal_labels_by_id: std::collections::HashMap::from([(
                    "default".into(),
                    "Terminal 1".into(),
                )]),
                active_terminal_id: "default".into(),
            }
        }
    }

    #[derive(Clone)]
    pub struct ShortcutRecorderState {
        pub command: String,
        pub commands: Vec<String>,
        pub numbered: bool,
        pub label: String,
        pub caption: String,
        pub replacing_rule: Option<serde_json::Value>,
        pub replacing_rules: Vec<serde_json::Value>,
        pub when_ast: Option<serde_json::Value>,
        pub recorded: Option<serde_json::Value>,
        pub error: String,
        pub saving: bool,
        pub reset_confirm: bool,
        pub held_modifiers: rune::Mods,
        pub captured_since_modifiers: bool,
        pub typed_character: Option<String>,
        pub unsupported_key: bool,
        pub pressed_until: Option<std::time::Instant>,
        pub focus_pending: bool,
        pub frozen_keybindings: Option<Vec<serde_json::Value>>,
        pub frozen_default_keybindings: Option<Vec<serde_json::Value>>,
    }

    pub struct ShellState {
        pub status: String,
        pub threads: Vec<ThreadRow>,
        pub projects: Vec<ProjectRow>,
        pub spaces: Vec<(String, String)>,
        pub more_menu_open: bool,
        pub sidebar_surface_menu_open: bool,
        pub sidebar_search_open: bool,
        pub sidebar_search_input: rune::TextEdit,
        pub sidebar_palette_open: bool,
        pub sidebar_palette_input: rune::TextEdit,
        pub sidebar_palette_selected: usize,
        pub sidebar_palette_server_query: String,
        pub sidebar_palette_server_matches: std::collections::HashMap<String, (String, i64)>,
        pub sidebar_palette_browse_query: String,
        pub sidebar_palette_browse_parent: String,
        pub sidebar_palette_browse_entries: Vec<(String, String)>,
        pub billing_status: String,
        pub billing_available: bool,
        pub billing_access: String,
        pub billing_can_checkout: bool,
        pub billing_can_manage: bool,
        pub billing_cancel_at_period_end: bool,
        pub billing_valid_until: String,
        pub billing_plans: Vec<BillingPlan>,
        pub billing_error: String,
        pub billing_busy: bool,
        pub sso_busy: bool,
        pub sso_error: String,
        pub ob_offer_account: bool,
        pub pair_status: String,
        pub pair_code: String,
        pub pair_invite_id: String,
        pub pair_expires_ms: i64,
        pub pair_error: String,
        pub pair_joined_names: String,
        pub pair_qr: Option<rune::Pixels>,
        pub import_scan: String,
        pub import_projects: Vec<(String, String, String, i64, bool)>,
        pub import_sources: Vec<(String, String, String, i64, String)>,
        pub import_running: bool,
        pub import_done: bool,
        pub disabled_providers: Vec<String>,
        pub canvas: crate::design_canvas::CanvasEditorState,
        pub browser_url_input: rune::TextEdit,
        pub browser_current_url: String,
        pub browser_history: Vec<String>,
        pub browser_history_idx: usize,
        pub browser_title: String,
        pub browser_status: String,
        pub browser_preview_text: String,
        pub browser_engine: String,
        pub browser_frame: Option<rune::Pixels>,
        pub browser_viewport_size: [f32; 2],
        pub window_viewport_size: [f32; 2],
        pub collapsed_projects: Vec<String>,
        pub projects_sort_alpha: bool,
        pub composer_thread_mode: String,
        pub plugins_tab: String,
        pub plugins_provider_filter: String,
        pub plugin_provider_hover: String,
        pub plugins_search_input: rune::TextEdit,
        pub skills_search_input: rune::TextEdit,
        pub plugin_capabilities: Vec<ProviderCapabilityRow>,
        pub plugin_library_cache: std::collections::HashMap<String, PluginLibraryCacheEntry>,
        pub plugin_library_active_cache_key: String,
        pub plugin_server_cwd: String,
        pub plugin_rows: Vec<PluginCatalogRow>,
        pub plugin_logo_cache: std::collections::HashMap<String, Option<rune::Pixels>>,
        pub plugin_logo_pending: std::collections::HashSet<String>,
        pub skill_rows: Vec<SkillCatalogRow>,
        pub plugins_loading: bool,
        pub plugins_error: String,
        pub plugins_warnings: Vec<String>,
        pub plugins_workspace_missing: bool,
        pub plugins_installed_count: usize,
        pub skills_enabled_count: usize,
        pub installed_plugins: Vec<String>,
        pub mods: Vec<crate::mods_ui::ShellModItem>,
        pub mod_slots: Vec<crate::mods_ui::ShellSlotRender>,
        pub quota_title: String,
        pub quota_value: String,
        pub quota_detail: String,
        pub cr_sort_menu_open: bool,
        pub review_sort: String,
        pub review_kind_tab: String,
        pub review_rows_shown: usize,
        pub cr_filter_menu_open: bool,
        pub cr_more_menu_open: bool,
        pub cr_merge_menu_open: bool,
        pub cr_detail_menu_open: bool,
        pub cr_filter_state: String,
        pub sidebar_hidden: bool,
        pub sidebar_chats_open: bool,
        pub runtime_mode: String,
        pub interaction_mode: String,
        pub runtime_menu_open: bool,
        pub rail_pins: Vec<String>,
        pub extras_menu_open: bool,
        pub account_popover_open: bool,
        pub explorer_expanded: Vec<String>,
        pub explorer_file_root: String,
        pub explorer_file_path: String,
        pub explorer_file_input: TextEdit,
        pub explorer_file_original: String,
        pub explorer_file_version: String,
        pub explorer_file_encoding: String,
        pub explorer_file_line_ending: String,
        pub explorer_file_loading: bool,
        pub explorer_file_saving: bool,
        pub explorer_file_truncated: bool,
        pub archive_search_input: TextEdit,
        pub archive_delete_confirm: Option<String>,
        pub window_focused: bool,
        pub extras_view: String,
        pub fast_mode: bool,
        pub settings_toggles: std::collections::HashMap<String, bool>,
        pub appearance_density: usize,
        pub appearance_chat_width: usize,
        pub appearance_bg_style: usize,
        pub appearance_bg_intensity: u8,
        pub terminal_font_size_px: u16,
        pub terminal_font_size_input: TextEdit,
        pub terminal_font_family_input: TextEdit,
        pub terminal_searches: std::collections::HashMap<String, TerminalSearchState>,
        pub attachments: Vec<String>,
        pub todos: Vec<(String, String, bool)>,
        pub automations: Vec<AutomationRow>,
        pub review_items: Vec<ReviewRow>,
        pub review_selected: Option<String>,
        pub review_detail_title: String,
        pub review_detail_state: String,
        pub review_detail_repo_line: String,
        pub review_detail_author: String,
        pub review_detail_created: String,
        pub review_detail_branches: String,
        pub review_comments: Vec<ReviewComment>,
        pub review_labels: Vec<String>,
        pub review_checks: Vec<(String, String)>,
        pub review_detail_mergeable: String,
        pub review_detail_is_draft: bool,
        pub review_detail_base: String,
        pub review_detail_reviewers: Vec<String>,
        pub review_checks_expanded: bool,
        pub review_tab: String,
        pub review_diff: String,
        pub review_diff_truncated: bool,
        pub review_diff_state: String,
        pub review_detail_body: String,
        pub review_detail_meta: String,
        pub automation_selected: Option<String>,
        pub automation_dialog_open: bool,
        pub automation_delete_confirm: Option<String>,
        pub automation_edit_name: rune::TextEdit,
        pub automation_schedule_kind: String,
        pub automation_schedule_menu_open: bool,
        pub automation_worktree_mode: String,
        pub automation_worktree_menu_open: bool,
        pub automation_project_menu_open: bool,
        pub automation_project_id: String,
        pub automation_mode: String,
        pub automation_mode_menu_open: bool,
        pub automation_runtime: String,
        pub automation_runtime_menu_open: bool,
        pub automation_iterations: String,
        pub automation_iterations_menu_open: bool,
        pub automation_template_menu_open: bool,
        pub automation_model: String,
        pub automation_model_menu_open: bool,
        pub automation_day_of_week: i32,
        pub automation_day_menu_open: bool,
        pub automation_interval: i64,
        pub automation_interval_menu_open: bool,
        pub automation_cron_input: rune::TextEdit,
        pub automation_once_input: rune::TextEdit,
        pub automation_edit_prompt: rune::TextEdit,
        pub automation_name_input: rune::TextEdit,
        pub automation_prompt_input: rune::TextEdit,
        pub task_input: rune::TextEdit,
        pub inbox_input: rune::TextEdit,
        pub review_comment_input: rune::TextEdit,
        pub cr_search_input: rune::TextEdit,
        pub recap_top_model: String,
        pub recap_model_tokens: i64,
        pub recap_model_turns: i64,
        pub recap_proj_title: String,
        pub recap_proj_prompts: i64,
        pub recap_proj_tokens: i64,
        pub recap_agent_ms: i64,
        pub recap_failed_turns: i64,
        pub recap_cache_tokens: i64,
        pub recap_chats: i64,
        pub recap_total_tokens: i64,
        pub recap_hour_tokens: Vec<i64>,
        pub recap_hour_prompts: Vec<i64>,
        pub account_state: String,
        pub mates_intro_open: bool,
        pub recap_today_prompts: i64,
        pub recap_today_tokens: i64,
        pub recap_yesterday_prompts: i64,
        pub recap_yesterday_tokens: i64,
        pub terminal_output: String,
        pub terminal_output_rev: u64,
        pub terminal_cursor_blink_on: bool,
        pub terminal_outputs: std::collections::HashMap<String, String>,
        pub terminal_output_seqs: std::collections::HashMap<String, u64>,
        pub terminal_cwds: std::collections::HashMap<String, String>,
        pub terminal_link_hovers: std::collections::HashMap<String, crate::terminal_emulator::TerminalLinkMatch>,
        pub terminal_link_cache: std::collections::HashMap<
            String,
            (u64, u64, u16, u16, Vec<crate::terminal_emulator::TerminalLinkMatch>),
        >,
        pub terminal_emulators: std::collections::HashMap<String, crate::terminal_emulator::TerminalEmulator>,
        pub terminal_running: std::collections::HashSet<String>,
        pub terminal_activity_running: std::collections::HashSet<String>,
        pub terminal_close_confirm: Option<(String, String)>,
        pub terminal_workspaces: std::collections::HashMap<String, TerminalWorkspaceState>,
        pub terminal_active: bool,
        pub terminal_input: TextEdit,
        pub workspace_terminal_input: TextEdit,
        pub selected_thread: Option<String>,
        pub sidechat_thread_id: String,
        pub sidechat_input: TextEdit,
        pub sidechat_messages: Vec<MessageRow>,
        pub sidechat_loading: bool,
        pub sidechat_creating: bool,
        pub messages: Vec<MessageRow>,
        pub tools: Vec<ToolRow>,
        pub expanded_turns: std::collections::HashSet<String>,
    pub visuals: Vec<VisualRow>,
        pub visual_tab_active: std::collections::HashMap<String, usize>,
        pub expanded_tool: Option<String>,
        pub expanded_group: Option<String>,
        pub thread_menu: Option<(String, f32, f32)>,
        pub thread_menu_delete_confirm: Option<String>,
        pub rename_thread: Option<String>,
        pub rename_input: TextEdit,
        pub tools_overflow_open: bool,
        pub user_msg_expanded: Option<String>,
    pub hover_user_msg: Option<String>,
        pub prompt: TextEdit,
        pub model_name: String,
        pub model_slug: String,
        pub sticky_model_selections: std::collections::BTreeMap<String, StickyModelSelection>,
        pub sticky_active_instance_id: String,
        pub effort: usize,
        pub picker_open: bool,
        pub picker_search: TextEdit,
        pub models: Vec<ModelOption>,
        pub model_instances: std::collections::BTreeMap<(String, String), Vec<String>>,
        pub starred: Vec<StarredModelPreset>,
        pub picker_tab: String,
        pub picker_tabs_scroll_x: rune::Live<f32>,
        pub working: bool,
        pub env_panel_open: bool,
        pub toasts: Vec<ToastRow>,
        pub seen_provider_toast_keys: std::collections::HashSet<String>,
        pub surface: String,
        pub tasks_view: String,
        pub model_explicit: bool,
        pub settings_section: String,
        pub settings_search_input: rune::TextEdit,
        pub keybindings: Vec<serde_json::Value>,
        pub default_keybindings: Vec<serde_json::Value>,
        pub keybindings_loaded: bool,
        pub keybindings_config_path: String,
        pub keybindings_file_opening: bool,
        pub keybindings_file_error: String,
        pub shortcut_recorder: Option<ShortcutRecorderState>,
        pub shortcut_reset_all_confirm: bool,
        pub shortcut_reset_focus_pending: bool,
        pub settings_restore_confirm: bool,
        pub settings_restore_focus_pending: bool,
        pub feedback_open: bool,
        pub feedback_category: Option<String>,
        pub feedback_input: rune::TextEdit,
        pub feedback_details_height: f32,
        pub feedback_sending: bool,
        pub feedback_focus_pending: bool,
        pub shortcuts_search_input: rune::TextEdit,
        pub sidebar_mode: String,
        pub dock_panes: Vec<String>,
        pub dock_active: String,
        pub providers_failed: Vec<String>,
        pub provider_rows: Vec<ProviderRow>,
        pub provider_account_options: Vec<ProviderAccountOption>,
        pub codex_selected_account_id: String,
        pub default_provider: String,
        pub default_provider_instance_id: String,
        pub default_account_menu_open: bool,
        /// Explicit/startup fallback only; render code must use `ui_dark_theme()` so
        /// System can follow live OS appearance changes.
        pub dark_theme: bool,
        pub theme_mode: String,
        pub tour_step: i32,
        pub onboarding_step: i32,
        pub transcript_visible_limit: usize,
    }


    #[derive(Default)]
    pub struct ToastRow {
        pub id: u64,
        pub title: String,
        pub body: String,
        /// upstream actionProps/secondaryActionProps: provider-update toasts
        /// carry "Review updates" + "Update all".
        pub provider_actions: bool,
        /// Generic single action. `action_thread_id` is the archive Undo target;
        /// `action_path` is a file target opened in an available editor.
        pub action_label: String,
        pub action_thread_id: String,
        pub action_path: String,
    }

    #[derive(Clone, Default)]
    pub struct ProviderCapabilityRow {
        pub provider: String,
        pub plugins: bool,
        pub skills: bool,
        pub resolved: bool,
    }

    #[derive(Clone, Default)]
    pub struct PluginCatalogRow {
        pub id: String,
        pub name: String,
        pub display_name: String,
        pub short_description: String,
        pub description: String,
        pub category: String,
        pub developer_name: String,
        pub composer_icon: String,
        pub brand_color: String,
        pub marketplace_name: String,
        pub marketplace_path: String,
        pub installed: bool,
        pub logo: String,
        pub logo_pixels: Option<rune::Pixels>,
        pub logo_failed: bool,
    }

    #[derive(Clone, Default)]
    pub struct SkillCatalogRow {
        pub name: String,
        pub display_name: String,
        pub short_description: String,
        pub description: String,
        pub path: String,
        pub scope: String,
        pub enabled: bool,
    }

    #[derive(Clone, Default)]
    pub struct PluginLibraryCacheEntry {
        pub fetched_ms: u64,
        pub last_used_ms: u64,
        pub plugin_rows: Vec<PluginCatalogRow>,
        pub skill_rows: Vec<SkillCatalogRow>,
        pub warnings: Vec<String>,
        pub workspace_missing: bool,
        pub plugins_installed_count: usize,
        pub skills_enabled_count: usize,
        pub installed_plugins: Vec<String>,
    }

    /// React Query's default `gcTime`; plugin and skill discovery queries do
    /// not override it upstream. Model catalogs use a different cache path.
    pub(crate) const PLUGIN_DISCOVERY_GC_TIME_MS: u64 = 5 * 60_000;

    pub(crate) fn collect_plugin_library_cache_garbage(
        cache: &mut std::collections::HashMap<String, PluginLibraryCacheEntry>,
        active_key: Option<&str>,
        now_ms: u64,
    ) -> usize {
        let before = cache.len();
        cache.retain(|key, entry| {
            active_key == Some(key.as_str())
                || now_ms.saturating_sub(entry.last_used_ms) < PLUGIN_DISCOVERY_GC_TIME_MS
        });
        before - cache.len()
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ProviderAccountOption {
        pub instance_id: String,
        pub provider: String,
        pub label: String,
        pub enabled: bool,
        pub is_default: bool,
        pub accent_color: String,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct StickyModelSelection {
        pub provider: String,
        pub instance_id: String,
        pub slug: String,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct StarredModelPreset {
        pub provider: String,
        pub instance_id: String,
        pub slug: String,
        pub effort: Option<usize>,
        pub fast_mode: Option<bool>,
    }

    pub struct ProviderRow {
        pub provider: String,
        pub display: String,
        pub installed: bool,
        pub installed_version: String,
        pub latest_version: String,
        pub update_available: bool,
        pub status: String,
        pub auth_status: String,
        pub message: String,
    }

    pub struct ModelOption {
        pub provider: String,
        pub slug: String,
        pub name: String,
    }

    pub struct ThreadRowLite {
        pub id: String,
        pub title: String,
        pub preview: String,
        pub expired: bool,
        pub running: bool,
    }

    #[derive(Default)]
    pub struct ThreadRow {
        pub id: String,
        pub title: String,
        pub project_id: String,
        pub preview: String,
        pub needs_you: bool,
        pub needs_reason: String,
        pub turn_status: String,
        pub session_status: String,
        pub has_pending_approval: bool,
        pub has_pending_user_input: bool,
        pub has_thread_error: bool,
        pub time_display: String,
        pub provider: String,
        pub pinned: bool,
        pub has_worktree: bool,
        pub has_fork: bool,
        pub has_handoff: bool,
        pub has_pr: bool,
        pub sidechat_source_thread_id: String,
        pub sidechat_expired_at: String,
        pub archived_at: String,
        pub deleted_at: String,
        pub created_at: String,
        pub updated_at: String,
        pub parent_thread_id: String,
        pub subagent_agent_id: String,
        pub env_mode: String,
        pub interaction_mode: String,
        pub branch: String,
        pub worktree_path: String,
        pub working_directory: String,
        pub associated_worktree_path: String,
        pub associated_worktree_branch: String,
        pub associated_worktree_ref: String,
        pub model_selection: Value,
        pub runtime_mode: String,
    }

    #[derive(Default)]
    pub struct ProjectRow {
        pub id: String,
        pub name: String,
        pub root: String,
        pub kind: String,
        pub default_model_selection: Value,
    }

    #[derive(Clone)]
    pub struct AutomationRunRow {
        pub id: String,
        pub status: String,
        pub summary: String,
        pub time_display: String,
        pub unread: bool,
        pub thread_id: String,
    }

    #[derive(Clone)]
    pub struct AutomationRow {
        pub id: String,
        pub name: String,
        pub enabled: bool,
        pub detail: String,
        pub prompt: String,
        pub cadence: String,
        pub next_run_at: Option<String>,
        pub next_run_display: String,
        pub last_run_display: String,
        pub run_summary: String,
        pub memory: String,
        pub project_id: String,
        pub mode: String,
        pub runtime_mode: String,
        pub worktree_mode: String,
        pub status: String,
        pub unread: bool,
        pub run_id: String,
        pub runs: Vec<AutomationRunRow>,
    }

    pub struct TerminalSearchState {
        pub input: rune::TextEdit,
        pub open: bool,
        pub case_sensitive: bool,
        pub matches: Vec<crate::terminal_emulator::TerminalSearchMatch>,
        pub active_match: Option<usize>,
        pub cache_query: String,
        pub cache_case_sensitive: bool,
        pub cache_output_rev: u64,
        pub pending_due_clock: f64,
    }

    impl Default for TerminalSearchState {
        fn default() -> Self {
            Self {
                input: rune::TextEdit::new(""),
                open: false,
                case_sensitive: false,
                matches: Vec::new(),
                active_match: None,
                cache_query: String::new(),
                cache_case_sensitive: false,
                cache_output_rev: 0,
                pending_due_clock: 0.0,
            }
        }
    }

    #[derive(Clone)]
    pub struct ReviewComment {
        pub author: String,
        pub reltime: String,
        pub body: String,
    }

    pub struct ReviewRow {
        pub repository: String,
        pub project_id: String,
        pub number: i64,
        pub title: String,
        pub author: String,
        pub time_display: String,
        pub state: String,
        pub kind: String,
        pub is_draft: bool,
        pub pinned: bool,
        pub created_iso: String,
        pub updated_iso: String,
    }

    #[derive(Clone)]
    pub struct MessageRow {
        pub role: String,
        pub body: String,
        pub created_at: String,
    }

    #[derive(Clone)]
    pub struct VisualRow {
        pub visual_id: String,
        pub format: String,
        pub title: String,
        pub height: i64,
        pub spec: Option<String>,
        pub created_at: String,
    }

    #[derive(Clone)]
    pub struct ToolRow {
        pub tool_call_id: String,
        pub tool_name: String,
        pub command: String,
        pub label: String,
        pub output: String,
        pub status: String,
        pub created_at: String,
    }

    impl Default for ShellState {
        fn default() -> Self {
            ShellState {
                status: "connecting…".into(),
                threads: Vec::new(),
                projects: Vec::new(),
                spaces: Vec::new(),
                more_menu_open: false,
                sidebar_surface_menu_open: false,
                sidebar_search_open: false,
                sidebar_search_input: rune::TextEdit::default(),
                sidebar_palette_open: false,
                sidebar_palette_input: rune::TextEdit::default(),
                sidebar_palette_selected: 0,
                sidebar_palette_server_query: String::new(),
                sidebar_palette_server_matches: std::collections::HashMap::new(),
                sidebar_palette_browse_query: String::new(),
                sidebar_palette_browse_parent: String::new(),
                sidebar_palette_browse_entries: Vec::new(),
                billing_status: String::new(),
                billing_available: false,
                billing_access: "none".into(),
                billing_can_checkout: false,
                billing_can_manage: false,
                billing_cancel_at_period_end: false,
                billing_valid_until: String::new(),
                billing_plans: Vec::new(),
                billing_error: String::new(),
                billing_busy: false,
                sso_busy: false,
                sso_error: String::new(),
                ob_offer_account: true,
                pair_status: "idle".to_string(),
                pair_code: String::new(),
                pair_invite_id: String::new(),
                pair_expires_ms: 0,
                pair_error: String::new(),
                pair_joined_names: String::new(),
                pair_qr: None,
            import_scan: "idle".to_string(),
            import_projects: Vec::new(),
            import_sources: Vec::new(),
            import_running: false,
            import_done: false,
            disabled_providers: crate::load_disabled_providers(),
                canvas: crate::design_canvas::CanvasEditorState::starter_workspace(),
                browser_url_input: rune::TextEdit::new(""),
                browser_current_url: String::new(),
                browser_history: Vec::new(),
                browser_history_idx: 0,
                browser_title: String::new(),
                browser_status: String::new(),
                browser_preview_text: String::new(),
                browser_engine: "ego-lite".into(),
                browser_frame: None,
                browser_viewport_size: [0.0, 0.0],
                window_viewport_size: [0.0, 0.0],
                collapsed_projects: Vec::new(),
                projects_sort_alpha: false,
                composer_thread_mode: "worktree".into(),
                plugins_tab: "plugins".into(),
                plugins_provider_filter: "codex".into(),
                plugin_provider_hover: String::new(),
                plugins_search_input: rune::TextEdit::new(""),
                skills_search_input: rune::TextEdit::new(""),
                plugin_capabilities: Vec::new(),
                plugin_library_cache: std::collections::HashMap::new(),
                plugin_library_active_cache_key: String::new(),
                plugin_server_cwd: String::new(),
                plugin_rows: Vec::new(),
                plugin_logo_cache: std::collections::HashMap::new(),
                plugin_logo_pending: std::collections::HashSet::new(),
                skill_rows: Vec::new(),
                plugins_loading: false,
                plugins_error: String::new(),
                plugins_warnings: Vec::new(),
                plugins_workspace_missing: false,
                plugins_installed_count: 0,
                skills_enabled_count: 0,
                installed_plugins: Vec::new(),
                mods: crate::mods_ui::default_mods(),
                mod_slots: crate::mods_ui::default_slots(0),
                quota_title: "Left on Devin, weekly".into(),
                quota_value: "50%".into(),
                quota_detail: "Resets in 6d 6h".into(),
                cr_sort_menu_open: false,
                review_sort: "newest".into(),
                review_kind_tab: "all".into(),
                review_rows_shown: 10,
                cr_filter_menu_open: false,
                cr_more_menu_open: false,
            cr_merge_menu_open: false,
            cr_detail_menu_open: false,
                cr_filter_state: "open".into(),
                sidebar_hidden: false,
                sidebar_chats_open: true,
                runtime_mode: "full-access".into(),
                interaction_mode: "default".into(),
                runtime_menu_open: false,
                rail_pins: Vec::new(),
                extras_menu_open: false,
                account_popover_open: false,
                explorer_expanded: Vec::new(),
                explorer_file_root: String::new(),
                explorer_file_path: String::new(),
                explorer_file_input: TextEdit::new(""),
                explorer_file_original: String::new(),
                explorer_file_version: String::new(),
                explorer_file_encoding: String::new(),
                explorer_file_line_ending: String::new(),
                explorer_file_loading: false,
                explorer_file_saving: false,
                explorer_file_truncated: false,
                archive_search_input: TextEdit::new(""),
                archive_delete_confirm: None,
                window_focused: true,
            extras_view: "main".to_string(),
                fast_mode: false,
                settings_toggles: crate::default_layout_toggles(),
            appearance_density: 1,
            appearance_chat_width: 0,
            appearance_bg_style: 0,
            appearance_bg_intensity: 100,
            terminal_font_size_px: crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE,
            terminal_font_size_input: TextEdit::new(crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE.to_string()),
            terminal_font_family_input: TextEdit::new(""),
            terminal_searches: std::collections::HashMap::new(),
            attachments: Vec::new(),
            todos: Vec::new(),
            automations: Vec::new(),
            review_items: Vec::new(),
            review_selected: None,
            review_detail_title: String::new(),
            review_detail_state: String::new(),
            review_detail_repo_line: String::new(),
            review_detail_author: String::new(),
            review_detail_created: String::new(),
            review_detail_branches: String::new(),
            review_comments: Vec::new(),
            review_labels: Vec::new(),
            review_checks: Vec::new(),
                review_detail_mergeable: String::new(),
                review_detail_is_draft: false,
                review_detail_base: String::new(),
                review_detail_reviewers: Vec::new(),
                review_checks_expanded: false,
                review_tab: "summary".into(),
                review_diff: String::new(),
                review_diff_truncated: false,
                review_diff_state: "idle".into(),
            review_detail_body: String::new(),
            review_detail_meta: String::new(),
            automation_selected: None,
            automation_dialog_open: false,
            automation_delete_confirm: None,
            automation_edit_name: rune::TextEdit::new(""),
            automation_schedule_kind: "hourly".to_string(),
            automation_schedule_menu_open: false,
            automation_worktree_mode: "auto".to_string(),
            automation_worktree_menu_open: false,
            automation_project_menu_open: false,
            automation_project_id: String::new(),
            automation_mode: "standalone".to_string(),
            automation_mode_menu_open: false,
            automation_runtime: "approval-required".to_string(),
            automation_runtime_menu_open: false,
            automation_iterations: String::new(),
            automation_iterations_menu_open: false,
            automation_template_menu_open: false,
            automation_model: "deepseek/deepseek-v4.1-flash".to_string(),
            automation_model_menu_open: false,
            automation_day_of_week: 1,
            automation_day_menu_open: false,
            automation_interval: 1800,
            automation_interval_menu_open: false,
            automation_cron_input: rune::TextEdit::new("0 9 * * *"),
            automation_once_input: rune::TextEdit::new(""),
            automation_edit_prompt: rune::TextEdit::new(""),
            automation_name_input: rune::TextEdit::new(""),
            automation_prompt_input: rune::TextEdit::new(""),
            task_input: rune::TextEdit::new(""),
            inbox_input: rune::TextEdit::new(""),
                review_comment_input: rune::TextEdit::new(""),
                cr_search_input: rune::TextEdit::new(""),
            recap_top_model: String::new(),
            recap_model_tokens: 0,
            recap_model_turns: 0,
            recap_proj_title: String::new(),
            recap_proj_prompts: 0,
            recap_proj_tokens: 0,
            recap_agent_ms: 0,
            recap_failed_turns: 0,
            recap_cache_tokens: 0,
            recap_chats: 0,
            recap_total_tokens: 0,
            recap_hour_tokens: Vec::new(),
            recap_hour_prompts: Vec::new(),
            account_state: String::new(),
            mates_intro_open: false,
            recap_today_prompts: 0,
            recap_today_tokens: 0,
            recap_yesterday_prompts: 0,
            recap_yesterday_tokens: 0,
            terminal_output: String::new(),
            terminal_output_rev: 1,
            terminal_cursor_blink_on: true,
            terminal_outputs: std::collections::HashMap::new(),
            terminal_output_seqs: std::collections::HashMap::new(),
            terminal_cwds: std::collections::HashMap::new(),
            terminal_link_hovers: std::collections::HashMap::new(),
            terminal_link_cache: std::collections::HashMap::new(),
            terminal_emulators: std::collections::HashMap::new(),
            terminal_running: std::collections::HashSet::new(),
            terminal_activity_running: std::collections::HashSet::new(),
            terminal_close_confirm: None,
            terminal_workspaces: std::collections::HashMap::new(),
            terminal_active: false,
            terminal_input: TextEdit::new(""),
            workspace_terminal_input: TextEdit::new(""),
                selected_thread: None,
                sidechat_thread_id: String::new(),
                sidechat_input: TextEdit::new(""),
                sidechat_messages: Vec::new(),
                sidechat_loading: false,
                sidechat_creating: false,
                messages: Vec::new(),
            tools: Vec::new(),
            expanded_turns: std::collections::HashSet::new(),
            visuals: Vec::new(),
            visual_tab_active: std::collections::HashMap::new(),
            expanded_tool: None,
            expanded_group: None,
            thread_menu: None,
            thread_menu_delete_confirm: None,
            rename_thread: None,
            rename_input: TextEdit::default(),
            tools_overflow_open: false,
            user_msg_expanded: None,
            hover_user_msg: None,
                prompt: TextEdit::new(""),
                model_name: "Sol 6.2".into(),
                effort: 2,
                picker_open: std::env::var("SYNARA_PICKER_OPEN").is_ok(),
                picker_search: TextEdit::new(""),
                models: Vec::new(),
                model_instances: std::collections::BTreeMap::new(),
                starred: Vec::new(),
                model_slug: String::new(),
                sticky_model_selections: std::collections::BTreeMap::new(),
                sticky_active_instance_id: String::new(),
                picker_tab: "starred".to_string(),
                picker_tabs_scroll_x: rune::Live::new(0.0),
                working: false,
                env_panel_open: std::env::var("SYNARA_ENV_OPEN").is_ok(),
                toasts: Vec::new(),
                seen_provider_toast_keys: std::collections::HashSet::new(),
                surface: "chat".into(),
                tasks_view: "list".to_string(),
                model_explicit: false,
                settings_section: "general".into(),
                settings_search_input: rune::TextEdit::default(),
                keybindings: Vec::new(),
                default_keybindings: Vec::new(),
                keybindings_loaded: false,
                keybindings_config_path: String::new(),
                keybindings_file_opening: false,
                keybindings_file_error: String::new(),
                shortcut_recorder: None,
                shortcut_reset_all_confirm: false,
                shortcut_reset_focus_pending: false,
                settings_restore_confirm: false,
                settings_restore_focus_pending: false,
                feedback_open: false,
                feedback_category: None,
                feedback_input: rune::TextEdit::default(),
                feedback_details_height: 112.0,
                feedback_sending: false,
                feedback_focus_pending: false,
                shortcuts_search_input: rune::TextEdit::default(),
                sidebar_mode: "home".into(),
                dock_panes: Vec::new(),
                dock_active: String::new(),
                providers_failed: Vec::new(),
                provider_rows: Vec::new(),
                provider_account_options: crate::derive_provider_account_options(&serde_json::json!({}), &[]),
                codex_selected_account_id: String::new(),
                default_provider: crate::DEFAULT_NEW_CHAT_PROVIDER.into(),
                default_provider_instance_id: String::new(),
                default_account_menu_open: false,
                dark_theme: crate::system_dark_mode(),
                theme_mode: "system".to_string(),
                tour_step: -1,
                onboarding_step: if crate::onboarding_seen() { -1 } else { 0 },
                transcript_visible_limit: 80,
            }
        }
    }

    pub fn apply_thread_detail(s: &mut ShellState, detail: &Value) {
        let Some(messages) = detail
            .get("thread")
            .and_then(|t| t.get("messages"))
            .and_then(Value::as_array)
        else {
            return;
        };
        let mut rows: Vec<(String, MessageRow)> = messages
            .iter()
            .filter_map(|m| {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("assistant");
                let body = m.get("text").and_then(Value::as_str).unwrap_or("");
                if body.trim().is_empty() {
                    return None;
                }
                let created = m
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                Some((
                    created.clone(),
                    MessageRow {
                        role: role.to_string(),
                        body: body.to_string(),
                        created_at: created,
                    },
                ))
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let mut merged: Vec<MessageRow> = rows.into_iter().map(|(_, r)| r).collect();
        // keep optimistic USER bubbles the journal has not stored yet — the
        // canonical list replacing them wholesale is what wiped fresh bubbles.
        // assistant rows stream through the canonical list only, or every chunk
        // snapshot would survive as a duplicate.
        for local in &s.messages {
            if local.role != "user" {
                continue;
            }
            let present = merged
                .iter()
                .any(|m| m.role == local.role && m.body == local.body);
            if !present {
                merged.push(local.clone());
            }
        }
        merged.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        // derive the sidebar preview locally: the list snapshot's preview only
        // refreshes when shell events fire, while detail refetches are certain.
        if let Some(tid) = detail
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
        {
            if let Some(last_assistant) = merged
                .iter()
                .rev()
                .find(|m| m.role == "assistant" && !m.body.trim().is_empty())
            {
                let cleaned: String = last_assistant
                    .body
                    .chars()
                    .filter(|c| !matches!(c, '#' | '*' | '_' | '`'))
                    .collect();
                let flat: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview: String = flat.chars().take(120).collect();
                if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid) {
                    t.preview = preview;
                }
            }
        }
        // tool-call activities merge inProgress/completed by toolCallId (upstream
        // transcript renders them as compact work rows interleaved in the timeline).
        let mut tools: Vec<ToolRow> = Vec::new();
        if let Some(acts) = detail
            .get("thread")
            .and_then(|t| t.get("activities"))
            .and_then(Value::as_array)
        {
            for a in acts {
                if a.get("kind").and_then(Value::as_str) != Some("command_execution") {
                    continue;
                }
                let pl = a.get("payload").cloned().unwrap_or(serde_json::json!({}));
                let tcid = pl
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let status = pl
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let created = a
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input = pl.get("input").cloned().unwrap_or(serde_json::json!({}));
                let command = input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let label = input
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let output = pl
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tool_name = pl
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match tools.iter().position(|t: &ToolRow| t.tool_call_id == tcid) {
                    Some(i) => {
                        let t = &mut tools[i];
                        if status == "completed" || status == "failed" {
                            t.status = status.clone();
                            if !output.is_empty() {
                                t.output = output.clone();
                            }
                        }
                        if t.label.is_empty() && !label.is_empty() {
                            t.label = label.clone();
                        }
                        if t.command.is_empty() && !command.is_empty() {
                            t.command = command.clone();
                        }
                    }
                    None => {
                        tools.push(ToolRow {
                            tool_call_id: tcid,
                            tool_name,
                            command,
                            label,
                            output,
                            status,
                            created_at: created,
                        });
                    }
                }
            }
        }
        tools.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        s.tools = tools;
        // visual.shown activities: keep any spec already fetched, merge by id.
        if let Some(acts) = detail
            .get("thread")
            .and_then(|t| t.get("activities"))
            .and_then(Value::as_array)
        {
            for a in acts {
                if a.get("kind").and_then(Value::as_str) != Some("visual.shown") {
                    continue;
                }
                let pl = a.get("payload").cloned().unwrap_or(serde_json::json!({}));
                let vid = pl.get("visualId").and_then(Value::as_str).unwrap_or("").to_string();
                if vid.is_empty() {
                    continue;
                }
                if s.visuals.iter().any(|v| v.visual_id == vid) {
                    continue;
                }
                s.visuals.push(VisualRow {
                    visual_id: vid,
                    format: pl.get("format").and_then(Value::as_str).unwrap_or("components").to_string(),
                    title: pl.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                    height: pl.get("height").and_then(Value::as_i64).unwrap_or(0),
                    spec: None,
                    created_at: a.get("createdAt").and_then(Value::as_str).unwrap_or("").to_string(),
                });
            }
            s.visuals.sort_by(|x, y| x.created_at.cmp(&y.created_at));
        }
        s.messages = merged;
        let streaming_message = detail
            .get("thread")
            .and_then(|t| t.get("messages"))
            .and_then(Value::as_array)
            .map(|ms| {
                ms.iter().any(|m| {
                    m.get("streaming").and_then(Value::as_bool).unwrap_or(false)
                })
            })
            .unwrap_or(false);
        // upstream working state follows the turn, not just message flags
        let turn_running = detail
            .get("thread")
            .and_then(|t| t.get("latestTurn"))
            .and_then(|t| t.get("state"))
            .and_then(Value::as_str)
            .map(|st| st == "running" || st == "queued" || st == "pending")
            .unwrap_or(false);
        s.working = streaming_message || turn_running;
    }

    impl ShellState {
        pub fn terminal_storage_key(thread_id: &str, terminal_id: &str) -> String {
            format!("{thread_id}:{terminal_id}")
        }

        pub fn terminal_thread_key(&self) -> String {
            self.selected_thread.clone().unwrap_or_else(|| "shell".to_string())
        }

        pub fn terminal_workspace_for(&self, thread_id: &str) -> TerminalWorkspaceState {
            self.terminal_workspaces
                .get(thread_id)
                .cloned()
                .unwrap_or_default()
        }

        pub fn terminal_workspace_mut(&mut self, thread_id: &str) -> &mut TerminalWorkspaceState {
            self.terminal_workspaces
                .entry(thread_id.to_string())
                .or_default()
        }

        pub fn workspace_terminal_key_for(&self, thread_id: &str) -> (String, String) {
            let terminal_id = self
                .terminal_workspaces
                .get(thread_id)
                .map(|state| state.active_terminal_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| "default".to_string());
            (thread_id.to_string(), terminal_id)
        }

        pub fn workspace_terminal_key(&self) -> (String, String) {
            let thread_id = self.terminal_thread_key();
            self.workspace_terminal_key_for(&thread_id)
        }

        pub fn dock_terminal_key(&self) -> (String, String) {
            (self.terminal_thread_key(), "dock-terminal".to_string())
        }

        pub fn terminal_output_for(&self, thread_id: &str, terminal_id: &str) -> &str {
            self.terminal_outputs
                .get(&Self::terminal_storage_key(thread_id, terminal_id))
                .map(String::as_str)
                .unwrap_or("")
        }

        pub fn terminal_key_running(&self, thread_id: &str, terminal_id: &str) -> bool {
            self.terminal_running
                .contains(&Self::terminal_storage_key(thread_id, terminal_id))
        }

        pub fn terminal_emulator_mut(&mut self, key: &str) -> &mut crate::terminal_emulator::TerminalEmulator {
            self.terminal_emulators.entry(key.to_string()).or_insert_with(|| {
                crate::terminal_emulator::TerminalEmulator::new(
                    crate::terminal_emulator::TERMINAL_DEFAULT_ROWS,
                    crate::terminal_emulator::TERMINAL_DEFAULT_COLS,
                )
            })
        }

        pub fn terminal_emulator_for(&self, thread_id: &str, terminal_id: &str) -> Option<&crate::terminal_emulator::TerminalEmulator> {
            self.terminal_emulators.get(&Self::terminal_storage_key(thread_id, terminal_id))
        }

        pub fn remove_terminal_emulator(&mut self, thread_id: &str, terminal_id: &str) {
            // Keep the output sequence watermark: a batch already emitted by the
            // backend can arrive after the exit/close event that removes the
            // emulator, and must still be filtered as a replay. Reopening the
            // terminal installs a fresh snapshot watermark.
            self.terminal_emulators.remove(&Self::terminal_storage_key(thread_id, terminal_id));
        }

        pub fn set_terminal_output_for(
            &mut self,
            thread_id: &str,
            terminal_id: &str,
            next: String,
            output_seq: u64,
        ) {
            let key = Self::terminal_storage_key(thread_id, terminal_id);
            let emulator = self.terminal_emulator_mut(&key);
            emulator.reset();
            emulator.process(&next);
            self.terminal_output_seqs.insert(key.clone(), output_seq);
            self.terminal_outputs.insert(key, next);
            self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
        }

        pub fn append_terminal_output_for(
            &mut self,
            thread_id: &str,
            terminal_id: &str,
            data: &str,
            sequence: Option<u64>,
        ) -> bool {
            let key = Self::terminal_storage_key(thread_id, terminal_id);
            if let Some(sequence) = sequence {
                let restored = self.terminal_output_seqs.get(&key).copied().unwrap_or(0);
                if sequence <= restored {
                    return false;
                }
                self.terminal_output_seqs.insert(key.clone(), sequence);
            }
            self.terminal_emulator_mut(&key).process(data);
            let output = self.terminal_outputs.entry(key).or_default();
            output.push_str(data);
            crate::bridge::trim_terminal_scrollback(output, 200_000);
            self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
            true
        }

        pub fn clear_terminal_output_for(&mut self, thread_id: &str, terminal_id: &str) {
            let key = Self::terminal_storage_key(thread_id, terminal_id);
            self.terminal_emulator_mut(&key).reset();
            self.terminal_outputs.insert(key, String::new());
            self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
        }

        pub fn set_terminal_output(&mut self, next: String) {
            self.terminal_output = next;
            self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
        }
        pub fn append_terminal_output(&mut self, data: &str) {
            self.terminal_output.push_str(data);
            crate::bridge::trim_terminal_scrollback(&mut self.terminal_output, 200_000);
            self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
        }
        pub fn clear_terminal_output(&mut self) {
            self.terminal_output.clear();
            self.terminal_output_rev = self.terminal_output_rev.wrapping_add(1).max(1);
        }
    }

    fn turn_active(status: &str) -> bool {
        matches!(status, "running" | "in-progress" | "in_progress" | "inProgress" | "streaming" | "started" | "queued" | "pending")
    }

    fn turn_terminal(status: &str) -> bool {
        matches!(status, "completed" | "failed" | "error" | "interrupted" | "cancelled" | "canceled")
    }

    fn subtree_ids(threads: &[ThreadRow], root: &str) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        let mut stack = vec![root.to_string()];
        while let Some(id) = stack.pop() {
            if !out.insert(id.clone()) {
                continue;
            }
            for child in threads.iter().filter(|t| t.parent_thread_id == id) {
                stack.push(child.id.clone());
            }
        }
        out
    }

    fn root_thread_id(threads: &[ThreadRow], id: &str) -> String {
        let mut current = id.to_string();
        for _ in 0..32 {
            let Some(thread) = threads.iter().find(|t| t.id == current) else {
                return current;
            };
            if thread.parent_thread_id.is_empty() {
                return current;
            }
            current = thread.parent_thread_id.clone();
        }
        current
    }

    pub fn apply_snapshot(s: &mut ShellState, snap: &Value) {
        let had_prior_threads = !s.threads.is_empty();
        let prior_thread_alerts: std::collections::HashMap<String, (bool, String)> = s
            .threads
            .iter()
            .map(|t| (t.id.clone(), (t.needs_you, t.turn_status.clone())))
            .collect();
        s.provider_rows = snap
            .get("providers")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        let provider = r.get("provider").and_then(Value::as_str).unwrap_or("").to_string();
                        if provider.is_empty() {
                            return None;
                        }
                        Some(ProviderRow {
                            display: r
                                .get("displayName")
                                .and_then(Value::as_str)
                                .unwrap_or(&provider)
                                .to_string(),
                            installed: r.get("installed").and_then(Value::as_bool).unwrap_or(false),
                            installed_version: r
                                .get("installedVersion")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            latest_version: r
                                .pointer("/versionAdvisory/latestVersion")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            update_available: r
                                .pointer("/versionAdvisory/updateAvailable")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            status: r.get("status").and_then(Value::as_str).unwrap_or("").to_string(),
                            auth_status: r.get("authStatus").and_then(Value::as_str).unwrap_or("").to_string(),
                            message: r.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
                            provider,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        // upstream: keyed by the complete provider/version set so a dismissed
        // prompt never reappears until a genuinely new update set arrives.
        let updates: Vec<&ProviderRow> = s.provider_rows.iter().filter(|p| p.update_available).collect();
        if !updates.is_empty() {
            let mut key_parts: Vec<String> = updates
                .iter()
                .map(|p| format!("{}@{}", p.provider, p.latest_version))
                .collect();
            key_parts.sort();
            let notification_key = key_parts.join(",");
            if !s.seen_provider_toast_keys.contains(&notification_key)
                && !s.toasts.iter().any(|t| t.provider_actions)
                && std::env::var("SYNARA_NO_UPDATE_TOAST").is_err()
            {
                s.seen_provider_toast_keys.insert(notification_key);
                let n = updates.len();
                let first = updates[0].display.clone();
                let (title, body) = if n == 1 {
                    (
                        format!("{first} update available"),
                        format!("{first} has a newer version available."),
                    )
                } else {
                    (
                        format!("{n} provider updates available"),
                        format!(
                            "{} and {} more provider{} have newer versions available.",
                            first,
                            n - 1,
                            if n == 2 { "" } else { "s" }
                        ),
                    )
                };
                s.toasts.push(ToastRow { id: 900, title, body, provider_actions: true, ..Default::default() });
            }
        }
        s.projects = snap
            .get("projects")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        Some(ProjectRow {
                            id: r.get("id")?.as_str()?.to_string(),
                            name: r
                                .get("title")
                                .or_else(|| r.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("Project")
                                .to_string(),
                            root: r
                                .get("workspaceRoot")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            kind: r
                                .get("kind")
                                .and_then(Value::as_str)
                                .unwrap_or("project")
                                .to_string(),
                            default_model_selection: r
                                .get("defaultModelSelection")
                                .cloned()
                                .unwrap_or(Value::Null),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        s.spaces = snap
            .get("spaces")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        Some((
                            r.get("id")?.as_str()?.to_string(),
                            r.get("title")
                                .or_else(|| r.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("Void")
                                .to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        s.threads = snap
            .get("threads")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|r| {
                        Some(ThreadRow {
                            id: r.get("id")?.as_str()?.to_string(),
                            title: r
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("Untitled")
                                .to_string(),
                            project_id: r
                                .get("projectId")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            preview: r
                                .get("latestReplyPreview")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            needs_you: r.get("hasPendingApprovals").and_then(Value::as_bool).unwrap_or(false)
                                || r.get("hasPendingUserInput").and_then(Value::as_bool).unwrap_or(false)
                                || r.get("has_actionable_proposed_plan").and_then(Value::as_bool).unwrap_or(false),
                            needs_reason: if r.get("hasPendingApprovals").and_then(Value::as_bool).unwrap_or(false) {
                                "approve a command".to_string()
                            } else if r.get("hasPendingUserInput").and_then(Value::as_bool).unwrap_or(false) {
                                "has a question".to_string()
                            } else if r.get("has_actionable_proposed_plan").and_then(Value::as_bool).unwrap_or(false) {
                                "plan ready".to_string()
                            } else {
                                String::new()
                            },
                            turn_status: r.get("latestTurn")
                                .and_then(|t| t.get("status").or_else(|| t.get("state")))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            session_status: r.get("session")
                                .and_then(|se| se.get("status"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            has_pending_approval: r.get("hasPendingApprovals").and_then(Value::as_bool).unwrap_or(false),
                            has_pending_user_input: r.get("hasPendingUserInput").and_then(Value::as_bool).unwrap_or(false),
                            has_thread_error: r.get("error").map(|value| !value.is_null()).unwrap_or(false),
                            provider: r.get("session")
                                .and_then(|se| se.get("providerName").or_else(|| se.get("provider_name")))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            pinned: r.get("isPinned").and_then(Value::as_bool).unwrap_or(false),
                            has_worktree: r.get("worktreePath").or_else(|| r.get("associatedWorktreePath")).and_then(Value::as_str).map(|v| !v.is_empty()).unwrap_or(false),
                            has_fork: r.get("forkSourceThreadId").and_then(Value::as_str).map(|v| !v.is_empty()).unwrap_or(false),
                            has_handoff: r.get("handoff").map(|v| !v.is_null()).unwrap_or(false),
                            has_pr: r.get("pullRequests").and_then(Value::as_array).map(|a| !a.is_empty()).unwrap_or(false)
                                || r.get("lastKnownPr").map(|v| !v.is_null()).unwrap_or(false),
                            sidechat_source_thread_id: r.get("sidechatSourceThreadId").and_then(Value::as_str).unwrap_or("").to_string(),
                            sidechat_expired_at: r.get("sidechatExpiredAt").and_then(Value::as_str).unwrap_or("").to_string(),
                            archived_at: r.get("archivedAt").and_then(Value::as_str).unwrap_or("").to_string(),
                            deleted_at: r.get("deletedAt").and_then(Value::as_str).unwrap_or("").to_string(),
                            created_at: r.get("createdAt").and_then(Value::as_str).unwrap_or("").to_string(),
                            updated_at: r.get("updatedAt").and_then(Value::as_str).unwrap_or("").to_string(),
                            parent_thread_id: r.get("parentThreadId").and_then(Value::as_str).unwrap_or("").to_string(),
                            subagent_agent_id: r.get("subagentAgentId").and_then(Value::as_str).unwrap_or("").to_string(),
                            env_mode: r.get("envMode").and_then(Value::as_str).unwrap_or("local").to_string(),
                            interaction_mode: r.get("interactionMode").and_then(Value::as_str).unwrap_or("").to_string(),
                            branch: r.get("branch").and_then(Value::as_str).unwrap_or("").to_string(),
                            worktree_path: r.get("worktreePath").and_then(Value::as_str).unwrap_or("").to_string(),
                            working_directory: r.get("workingDirectory").and_then(Value::as_str).unwrap_or("").to_string(),
                            associated_worktree_path: r.get("associatedWorktreePath").and_then(Value::as_str).unwrap_or("").to_string(),
                            associated_worktree_branch: r.get("associatedWorktreeBranch").and_then(Value::as_str).unwrap_or("").to_string(),
                            associated_worktree_ref: r.get("associatedWorktreeRef").and_then(Value::as_str).unwrap_or("").to_string(),
                            model_selection: r.get("modelSelection").cloned().unwrap_or(Value::Null),
                            runtime_mode: r.get("runtimeMode").and_then(Value::as_str).unwrap_or("full-access").to_string(),
                            time_display: {
                                let iso = r.get("latestTurn")
                                    .and_then(|t| t.get("completedAt").or_else(|| t.get("startedAt")))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if iso.is_empty() { String::new() } else { crate::commands::relative_time_pub(iso) }
                            },
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let desktop_enabled = s
            .settings_toggles
            .get("notif-desktop")
            .copied()
            .unwrap_or(true);
        if had_prior_threads && desktop_enabled && !crate::notifications::window_in_foreground(s.window_focused) {
            let wait_subagents = s
                .settings_toggles
                .get("notif-subagents")
                .copied()
                .unwrap_or(true);
            let mut notified_roots = std::collections::HashSet::new();
            let mut sent = 0usize;
            for t in &s.threads {
                if sent >= 3 || !t.archived_at.is_empty() || !t.deleted_at.is_empty() {
                    continue;
                }
                let Some((prior_needs, prior_status)) = prior_thread_alerts.get(&t.id) else {
                    continue;
                };
                if !*prior_needs && t.needs_you {
                    let reason = if t.needs_reason.is_empty() { "needs input".to_string() } else { t.needs_reason.clone() };
                    crate::notifications::desktop_notify(
                        "Synara needs you",
                        &format!("{}: {}", t.title, reason),
                    );
                    sent += 1;
                    continue;
                }
                if !turn_terminal(&t.turn_status) || *prior_status == t.turn_status {
                    continue;
                }
                if !turn_active(prior_status) && !prior_status.is_empty() && !turn_terminal(prior_status) {
                    continue;
                }
                if wait_subagents {
                    let root_id = root_thread_id(&s.threads, &t.id);
                    if notified_roots.contains(&root_id) {
                        continue;
                    }
                    let ids = subtree_ids(&s.threads, &root_id);
                    let any_active = s.threads.iter().any(|candidate| {
                        ids.contains(&candidate.id) && turn_active(&candidate.turn_status)
                    });
                    if any_active {
                        continue;
                    }
                    notified_roots.insert(root_id.clone());
                    let title = s
                        .threads
                        .iter()
                        .find(|candidate| candidate.id == root_id)
                        .map(|candidate| candidate.title.as_str())
                        .unwrap_or(t.title.as_str());
                    crate::notifications::desktop_notify(
                        if t.turn_status == "completed" { "Synara task finished" } else { "Synara task stopped" },
                        title,
                    );
                    sent += 1;
                } else {
                    crate::notifications::desktop_notify(
                        if t.turn_status == "completed" { "Synara task finished" } else { "Synara task stopped" },
                        &t.title,
                    );
                    sent += 1;
                }
            }
        }
    }
}

use state::ShellState;

// upstream sidebar thread card: star + bold title, then a muted subtitle line
// (message preview and project name); compact 2-row card, radius 8.
fn thread_sidebar_visible(t: &state::ThreadRow) -> bool {
    t.sidechat_source_thread_id.is_empty()
        && t.archived_at.is_empty()
        && t.deleted_at.is_empty()
}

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

fn thread_terminal_activity(s: &ShellState, thread_id: &str) -> bool {
    let prefix = format!("{thread_id}:");
    s.terminal_activity_running
        .iter()
        .any(|key| key.starts_with(&prefix))
}

fn thread_card(t: &state::ThreadRow, _project: String, selected: bool, tid: String, k: &Kit, _kbd: usize, density: usize, terminal_entry: bool, terminal_activity: bool) -> El {
    // upstream renderThreadRow: a 28px row — provider avatar (size-3) in the
    // leading glyph gutter, truncate-fade title, then the trailing cluster:
    // status slot (w-[15px]) with a 7px accent dot for a completed unread
    // turn and a spinner-ish dot while running.
    let density_scale = crate::type_scale::ui_density_scale(density);
    let running = matches!(t.turn_status.as_str(), "running" | "in-progress" | "inProgress" | "streaming" | "started");
    let unread_done = t.turn_status == "completed" && !selected;
    let tid2 = tid.clone();
    motion::interactive_row(
        row().key(format!("thread-{}", t.id))
            .role("button")
            .label(t.title.clone())
            .grow(1.0)
            .min_w(0.0)
            .h(28.0 * density_scale)
            .px(8.0)
            .gap(8.0 * density_scale)
            .items_center()
            .radius(8.0)
            .fill(if selected { k.c.layer_02 } else { Color::TRANSPARENT })
            .child(if terminal_entry {
                rune::icon(&rune_theme_opencode::icons::TERMINAL, 12.0)
                    .color(if terminal_activity { crate::theme::c("#14b8a6") } else { k.c.text_muted })
                    .into()
            } else {
                rune::icon(provider_glyph(&t.provider), 12.0)
                    .color(k.c.text_muted)
                    .into()
            })
            .child(
                el().key(format!("tt-{}", t.id)).min_w(0.0).shrink().child(
                    text(t.title.clone())
                        .font(type_::LABEL)
                        .color(k.c.text_base)
                        .truncate(),
                ),
            )
            .child(if terminal_activity && !terminal_entry {
                rune::icon(&rune_theme_opencode::icons::TERMINAL, 10.0)
                    .color(crate::theme::c("#14b8a6"))
                    .into()
            } else {
                el().key(format!("tta-{}", t.id)).w(0.0).into()
            })
            .child(if t.pinned && !_project.is_empty() {
                text(format!(" {}", _project))
                    .font(type_::LABEL)
                    .color(k.c.text_faint)
                    .into()
            } else {
                el().key(format!("tps-{}", t.id)).w(0.0).into()
            })
            .child(el().key(format!("tsp-{}", t.id)).grow(1.0))
            .child(if t.has_fork {
                rune::icon(&rune_theme_opencode::icons::BRANCH, 11.0).color(crate::theme::c("#10b981")).into()
            } else if t.has_handoff {
                rune::icon(&rune_theme_opencode::icons::BRANCH, 11.0).color(k.c.text_faint).into()
            } else if t.has_worktree {
                rune::icon(&rune_theme_opencode::icons::FOLDER, 10.0).color(k.c.text_faint).into()
            } else {
                el().key(format!("tmc-{}", t.id)).w(0.0).into()
            })
            .child(if t.has_pr {
                rune::icon(&rune_theme_opencode::icons::FORK, 11.0).color(k.c.text_faint).into()
            } else {
                el().key(format!("tpr-{}", t.id)).w(0.0).into()
            })
            .child(
                el().key(format!("tstatus-{}", t.id)).w(15.0).center().child(
                    if running {
                        motion::spin_stepped(
                            el().key(format!("trun-{}", t.id))
                                .size(12.0, 12.0)
                                .center()
                                .child(
                                    rune::icon(&crate::central_icons::CI_LOADING_CIRCLE, 11.0)
                                        .color(crate::theme::c("#0ea5e9")),
                                ),
                        )
                    } else if unread_done {
                        el().key(format!("tdot-{}", t.id))
                            .size(7.0, 7.0)
                            .radius(3.5)
                            .fill(crate::theme::c("#f2612d"))
                            .into()
                    } else {
                        el().key(format!("tnone-{}", t.id)).w(0.0).into()
                    },
                ),
            ),
        k.c.layer_02,
    )
    .on_press(move |_s: &mut ShellState| {
        crate::commands::send(crate::commands::ShellCommand::OpenThread(tid.clone()));
    })
    .pointer_buttons([rune::PointerButton::Secondary])
    .on_secondary_press(move |s: &mut ShellState, press, _tx| {
        s.thread_menu = Some((tid2.clone(), press.x, press.y));
    })
    .into()
}

fn spaces_sidebar(s: &ShellState, k: &Kit) -> El {
    // upstream rail spaces panel: every project grouped under its space (level 1),
    // drilling into a project lists its threads (level 2). all projects live in
    // the void space until spaces land in the backend model.
    let mut list = col().key("sidebar-spaces-list").gap(1.0).px(8.0).py(4.0);
    list = list.child(
        row().key("spaces-void-header")
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(6.0)
            .items_center()
            .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 11.0).color(k.c.text_muted))
            .child(
                text("Void".to_string()).font(type_::LABEL).color(k.c.text_base),
            ),
    );
    for p in &s.projects {
        let pid = p.id.clone();
        let pname = p.name.clone();
        let mut sub = col().key(format!("space-proj-{}", p.id)).gap(1.0);
        sub = sub.child(
            row().key(format!("space-proj-row-{}", p.id))
                .w_full()
                .px(8.0)
                .py(4.0)
                .gap(6.0)
                .items_center()
                .child(
                    el().key(format!("space-proj-ind-{}", p.id)).w(12.0).child(
                        text("›".to_string()).font(type_::LABEL).color(k.c.text_faint),
                    ),
                )
                .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 11.0).color(k.c.text_faint))
                .child(
                    text(pname).font(type_::LABEL).color(k.c.text_muted),
                ),
        );
        // drill-in: threads straight under the project row
        for t in s.threads.iter().filter(|t| t.project_id == p.id && thread_sidebar_visible(t)) {
            let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
            let tid = t.id.clone();
            let proj = p.name.clone();
            sub = sub.child(
                el().key(format!("space-thread-pad-{tid}"))
                    .pl(14.0)
                    .child(thread_card(t, proj, selected, tid.clone(), k, 10, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", thread_terminal_activity(s, &t.id))),
            );
            let _ = pid.clone();
        }
        list = list.child(sub);
    }
    let mut panel = col().key("sidebar")
        .w_full()
        .h_full();
    let sidebar_bg = crate::theme::c(if s.ui_dark_theme() { "#151515" } else { "#ffffff" });
    if !translucent_sidebar_on(s) {
        panel = panel.fill(sidebar_bg);
    }
    let panel = panel
        .child(
            row().key("sidebar-header-spaces")
                .padding(space::S3)
                .gap(4.0)
                .items_center()
                .child(
                    text("Spaces".to_string()).font(display_font(17.0)).color(k.c.text_base),
                ),
        )
        .child(
            el().key("sidebar-spaces-scroll").grow(1.0).child(list),
        )
        .into();
    if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("sidebar-vibrant", 240.0, s.ui_dark_theme(), [0.0; 4], panel)
    } else {
        el().key("sidebar-wrap").w(240.0).h_full().child(panel)
    }
}

fn sidebar(s: &ShellState, k: &Kit) -> El {
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    // upstream: threads grouped under their project header rows — unless the
    // spaces rail lens is active, which groups projects under space headers.
    if s.sidebar_mode == "spaces" {
        return spaces_sidebar(s, k);
    }
    let mut list = col().key("sidebar-list").gap(1.0).px(8.0).py(4.0);
    // upstream: "Projects" caption row with sort+add icons, then project rows or
    // the centered muted empty line; then the collapsible "Chats ›" section with
    // a flat thread list.
    let mut sidebar_projects: Vec<_> = s.projects.iter().filter(|p| p.kind == "project").collect();
    if s.projects_sort_alpha {
        sidebar_projects.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    } else {
        let latest_thread_update = |project_id: &str| {
            s.threads
                .iter()
                .filter(|t| t.project_id == project_id && thread_sidebar_visible(t))
                .map(|t| t.updated_at.as_str())
                .max()
                .unwrap_or("")
                .to_string()
        };
        sidebar_projects.sort_by(|a, b| {
            latest_thread_update(&b.id)
                .cmp(&latest_thread_update(&a.id))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
    }
    let all_collapsed = !sidebar_projects.is_empty()
        && sidebar_projects.iter().all(|p| s.collapsed_projects.contains(&p.id));
    let all_proj_ids: Vec<String> = sidebar_projects.iter().map(|p| p.id.clone()).collect();
    list = list.child(
        row().key("projects-header")
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(4.0)
            .items_center()
            .child(
                text("Projects")
                    .font(type_::LABEL)
                    .color(k.c.text_muted),
            )
            .child(el().key("proj-h-spacer").grow(1.0))
            .child(
                el().key("proj-h-collapse")
                    .role("button")
                    .label("Collapse all projects")
                    .px(4.0)
                    .py(3.0)
                    .radius(5.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0)
                            .color(k.c.text_faint),
                    )
                    .on_press(move |s: &mut ShellState| {
                        if all_collapsed {
                            s.collapsed_projects.clear();
                        } else {
                            s.collapsed_projects = all_proj_ids.clone();
                        }
                    }),
            )
            .child(
                el().key("proj-h-sort")
                    .role("button")
                    .label("Sort projects")
                    .px(4.0)
                    .py(3.0)
                    .radius(5.0)
                    .fill(if s.projects_sort_alpha { k.c.layer_02 } else { Color::TRANSPARENT })
                    .hover_fill(k.c.layer_02)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::OUTLINE_SLIDERS, 11.0)
                            .color(if s.projects_sort_alpha { k.c.text_base } else { k.c.text_faint }),
                    )
                    .on_press(|s: &mut ShellState| {
                        s.projects_sort_alpha = !s.projects_sort_alpha;
                    }),
            )
            .child(
                el().key("proj-h-add")
                    .role("button")
                    .label("Add project")
                    .px(4.0)
                    .py(3.0)
                    .radius(5.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::PLUS, 11.0)
                            .color(k.c.text_faint),
                    )
                    .on_press_tx(|_s: &mut ShellState, tx| {
                        crate::commands::open_project_folder_dialog(tx);
                    }),
            ),
    );
    if sidebar_projects.is_empty() {
        list = list.child(
            row().key("projects-empty")
                .w_full()
                .py(10.0)
                .justify_center()
                .child(
                    text("No projects yet")
                        .font(type_::LABEL)
                        .color(k.c.text_muted),
                ),
        );
    } else {
        for p in &sidebar_projects {
            let pid = p.id.clone();
            let pid_pin = p.id.clone();
            let pid_cr = p.id.clone();
            let pid_term = p.id.clone();
            let pid_new = p.id.clone();
            let pname_title = p.name.clone();
            let is_collapsed = s.collapsed_projects.contains(&p.id);
            let pin_key = format!("project:{}", p.id);
            let is_pinned_rail = s.rail_pins.contains(&pin_key);
            list = list.child(
                row().key(format!("proj-row-{}", p.id))
                    .w_full()
                    .h(28.0 * density_scale)
                    .px(6.0)
                    .gap(8.0 * density_scale)
                    .radius(7.0)
                    .hover_fill(k.c.layer_02)
                    .items_center()
                    .child(
                        row().key(format!("proj-toggle-{}", p.id))
                            .role("button")
                            .label(format!("Toggle {}", p.name))
                            .grow(1.0)
                            .gap(8.0 * density_scale)
                            .items_center()
                            .child(
                                rune::icon(&rune_theme_opencode::icons::FOLDER, 12.0)
                                    .color(k.c.text_muted),
                            )
                            .child(
                                text(p.name.clone())
                                    .font(type_::LABEL)
                                    .color(k.c.text_base),
                            )
                            .on_press(move |s: &mut ShellState| {
                                if let Some(pos) = s.collapsed_projects.iter().position(|x| x == &pid) {
                                    s.collapsed_projects.remove(pos);
                                } else {
                                    s.collapsed_projects.push(pid.clone());
                                }
                            }),
                    )
                    .child(
                        el().key(format!("proj-pin-{}", p.id))
                            .role("button")
                            .label(format!("Pin {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                text(if is_pinned_rail { "★" } else { "☆" })
                                    .font(type_::MONO_CAPTION)
                                    .color(if is_pinned_rail { crate::theme::c("#0169cc") } else { k.c.text_faint }),
                            )
                            .on_press(move |s: &mut ShellState| {
                                let pk = format!("project:{pid_pin}");
                                if let Some(pos) = s.rail_pins.iter().position(|x| x == &pk) {
                                    s.rail_pins.remove(pos);
                                } else {
                                    s.rail_pins.push(pk);
                                }
                            }),
                    )
                    .child(
                        el().key(format!("proj-cr-{}", p.id))
                            .role("button")
                            .label(format!("Open code review for {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                rune::icon(&rail_icons::RAIL_CODEREVIEW, 11.0)
                                    .color(k.c.text_faint),
                            )
                            .on_press(move |s: &mut ShellState| {
                                let _ = &pid_cr;
                                s.surface = "codereview".into();
                                crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                            }),
                    )
                    .child(
                        el().key(format!("proj-term-{}", p.id))
                            .role("button")
                            .label(format!("Create new terminal thread in {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                text(">_")
                                    .font(type_::MONO_CAPTION)
                                    .color(k.c.text_faint),
                            )
                            .on_press(move |s: &mut ShellState| {
                                s.surface = "chat".into();
                                crate::commands::send(crate::commands::ShellCommand::NewTerminalThread(
                                    pid_term.clone(),
                                ));
                            }),
                    )
                    .child(
                        el().key(format!("proj-new-{}", p.id))
                            .role("button")
                            .label(format!("Create new thread in {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                rune::icon(&rune_theme_opencode::icons::PLUS, 11.0)
                                    .color(k.c.text_faint),
                            )
                            .on_press(move |s: &mut ShellState| {
                                let _ = (&pid_new, &pname_title);
                                s.surface = "chat".into();
                                s.selected_thread = None;
                                s.messages.clear();
                                if !apply_sticky_model_selection(s) {
                                    apply_default_or_available_model_selection(s);
                                }
                            }),
                    ),
            );
            // upstream: project threads nest under the project row in the
            // 32px glyph gutter (pl-8).
            if is_collapsed {
                continue;
            }
            let q = s.sidebar_search_input.text.trim().to_ascii_lowercase();
            for t in s.threads.iter().filter(|t| {
                t.project_id == p.id
                    && thread_sidebar_visible(t)
                    && !t.pinned
                    && (q.is_empty()
                        || t.title.to_ascii_lowercase().contains(&q)
                        || t.preview.to_ascii_lowercase().contains(&q))
            }) {
                let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
                let tid = t.id.clone();
                list = list.child(
                    row().key(format!("pnest-{}", t.id))
                        .w_full()
                        .pl(18.0)
                        .child(thread_card(t, p.name.clone(), selected, tid, k, 0, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", thread_terminal_activity(s, &t.id))),
                );
            }
        }
    }
    // upstream: pinned threads surface in their own "Pinned" section above Chats.
    let q_pin = s.sidebar_search_input.text.trim().to_ascii_lowercase();
    let pinned: Vec<&state::ThreadRow> = s.threads.iter().filter(|t| {
        t.pinned
            && thread_sidebar_visible(t)
            && (q_pin.is_empty()
                || t.title.to_ascii_lowercase().contains(&q_pin)
                || t.preview.to_ascii_lowercase().contains(&q_pin))
    }).collect();
    if !pinned.is_empty() {
        list = list.child(
            row().key("pinned-header")
                .w_full()
                .px(8.0)
                .py(5.0)
                .child(
                    text("Pinned")
                        .font(type_::LABEL)
                        .color(k.c.text_muted),
                ),
        );
        for t in &pinned {
            let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
            let tid = t.id.clone();
            let proj = s
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            list = list.child(thread_card(t, proj, selected, tid, k, 0, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", thread_terminal_activity(s, &t.id)));
        }
    }
    let chats_open = s.sidebar_chats_open;
    list = list.child(
        row().key("chats-header")
            .role("button")
            .label("Chats")
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(4.0)
            .items_center()
            .child(
                text("Chats")
                    .font(type_::LABEL)
                    .color(k.c.text_muted),
            )
            .child(
                motion::disclosure_chevron(
                    el().key("chats-chevron")
                        .size(12.0, 12.0)
                        .center()
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CHEVRON_RIGHT, 9.0)
                                .color(k.c.text_faint),
                        ),
                    chats_open,
                ),
            )
            .on_press(|s: &mut ShellState| {
                s.sidebar_chats_open = !s.sidebar_chats_open;
            }),
    );
    let mut kbd_index = 0usize;
    if chats_open {
        if s.threads.is_empty() {
            list = list.child(
                row().key("chats-empty")
                    .w_full()
                    .px(8.0)
                    .py(4.0)
                    .child(
                        text("No chats yet")
                            .font(type_::LABEL)
                            .color(k.c.text_faint),
                    ),
            );
        }
        for t in s.threads.iter().filter(|t| !t.pinned && thread_sidebar_visible(t) && (t.project_id.is_empty() || !s.projects.iter().any(|p| p.id == t.project_id))) {
            let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
            let tid = t.id.clone();
            let proj = s
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            kbd_index += 1;
            list = list.child(thread_card(t, proj, selected, tid, k, kbd_index, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", thread_terminal_activity(s, &t.id)));
        }
    }
    let sidebar_border = crate::theme::c(if s.ui_dark_theme() { "#2a2a2a" } else { "#e0e0e0" });
    let sidebar_icon_muted = crate::theme::c(if s.ui_dark_theme() { "#6f6f6f" } else { "#71717a" });
    let sidebar_bg = crate::theme::c(if s.ui_dark_theme() { "#151515" } else { "#ffffff" });
    let mut panel = col().key("sidebar")
        .w(256.0)
        .h_full()
        .corners([10.0, 0.0, 0.0, 0.0])
        .border(1.0, sidebar_border);
    if !translucent_sidebar_on(s) {
        panel = panel.fill(sidebar_bg);
    }
    let panel_el = panel
        .child(
            row().key("sidebar-header")
                .px(16.0)
                .pt(14.0)
                .pb(8.0)
                .gap(5.0)
                .items_center()
                .child(
                    row().key("sh-surface-btn")
                        .role("button")
                        .label("Switch sidebar surface")
                        .gap(5.0)
                        .px(4.0)
                        .py(2.0)
                        .radius(6.0)
                        .items_center()
                        .hover_fill(k.c.layer_01)
                        .child(text("Synara").font(display_font(17.0).lh(22.0)).color(if s.ui_dark_theme() { crate::theme::c("#fcfcfc") } else { k.c.text_base }))
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 10.0)
                                .color(sidebar_icon_muted),
                        )
                        .on_press(|s: &mut ShellState| {
                            s.sidebar_surface_menu_open = !s.sidebar_surface_menu_open;
                        }),
                )
                .child(el().key("sh-spacer").grow(1.0))
                .child(
                    el().key("sh-search-btn")
                        .role("button")
                        .label("Search threads")
                        .size(22.0, 22.0)
                        .center()
                        .radius(6.0)
                        .hover_fill(k.c.layer_01)
                        .child(
                            rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 14.0)
                                .color(if s.sidebar_palette_open { k.c.text_base } else { sidebar_icon_muted }),
                        )
                        .on_press(|s: &mut ShellState| {
                            open_sidebar_palette(s);
                        }),
                )
                .child(el().key("sh-gap").w(8.0))
                .child(
                    el().key("sh-inbox-btn")
                        .role("button")
                        .label("Inbox")
                        .size(22.0, 22.0)
                        .center()
                        .radius(6.0)
                        .child(
                            rune::icon(&crate::central_icons::CI_NOTES, 15.0)
                                .color(sidebar_icon_muted),
                        )
                        .on_press(|s: &mut ShellState| {
                            s.surface = "inbox".into();
                            crate::commands::send(crate::commands::ShellCommand::FetchRecap);
                        }),
                ),
        )
        .child(
            row().key("new-thread-row")
                .mx(8.0)
                .h(28.0)
                .px(8.0)
                .gap(8.0)
                .radius(8.0)
                .items_center()
                .child(
                    rune::icon(&crate::central_icons::CI_COMPOSE_PENCIL, 15.0).color(if s.ui_dark_theme() { crate::theme::c("#fcfcfc") } else { k.c.text_base }),
                )
                .child(text("New thread").font(rune::TextStyle::new(13.5, 400.0).lh(19.0)).color(if s.ui_dark_theme() { crate::theme::c("#fcfcfc") } else { k.c.text_base }))
                .on_press(|_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::NewThread);
                }),
        )
        .child(if s.sidebar_search_open {
            row().key("sidebar-search-bar")
                .mx(12.0)
                .mb(6.0)
                .px(8.0)
                .py(5.0)
                .gap(6.0)
                .radius(8.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .items_center()
                .child(
                    rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 12.0)
                        .color(sidebar_icon_muted),
                )
                .child(
                    rune::text_input(&s.sidebar_search_input, type_::LABEL)
                        .key("sidebar-search-input")
                        .grow(1.0)
                        .placeholder("Filter threads…", k.c.text_faint)
                        .color(k.c.text_base)
                        .on_edit(|s: &mut ShellState| &mut s.sidebar_search_input),
                )
                .child(if !s.sidebar_search_input.text.is_empty() {
                    el().key("sidebar-search-clear")
                        .role("button")
                        .label("Clear search")
                        .px(4.0)
                        .child(text("\u{00d7}").font(type_::LABEL).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.sidebar_search_input = rune::TextEdit::default();
                        })
                } else {
                    el().key("sidebar-search-clear-empty").w(0.0)
                })
                .into()
        } else {
            el().key("sidebar-search-closed").h(0.0)
        })
        .child(list);
    if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("sidebar-vibrant", 256.0, s.ui_dark_theme(), [0.0; 4], panel_el)
    } else {
        panel_el
    }
}

fn rail(s: &ShellState, k: &Kit) -> El {
    // upstream far-left narrow icon rail (aligned below 36px top chrome bar, seamless #1d1d1d frame)
    let chrome_bg = crate::theme::c(if s.ui_dark_theme() { "#1d1d1d" } else { "#f7f7f7" });
    let pill_bg = crate::theme::c(if s.ui_dark_theme() { "#232323" } else { "#f0f0f0" });
    let mut strip = col().key("rail")
        .w(51.0)
        .h_full()
        .pt(10.0)
        .pb(10.0)
        .gap(6.0)
        .items_center();
    if !translucent_sidebar_on(s) {
        strip = strip.fill(chrome_bg);
    }
    // upstream rail: home, mates, inbox, design, spaces, tasks, code review, automations, hubs, more;
    // bottom cluster: help, account.
    let top: [&'static rune::Icon; 10] = [
        &rail_icons::RAIL_HOME,
        &rail_icons::RAIL_MATES,
        &rail_icons::RAIL_INBOX,
        &rail_icons::RAIL_CANVAS,
        &rail_icons::RAIL_SPACES,
        &rail_icons::RAIL_TASKS,
        &rail_icons::RAIL_CODEREVIEW,
        &rail_icons::RAIL_AUTOMATIONS,
        &rail_icons::RAIL_HUBS,
        &rail_icons::RAIL_MORE,
    ];
    let surfaces = ["chat", "synbot", "inbox", "design", "spaces", "tasks", "codereview", "automations", "hubs", "more"];
    let any_auto_running = s.automations.iter().any(|a| a.status == "running");
    for (i, ic) in top.iter().enumerate() {
        let surface = surfaces.get(i).unwrap_or(&"chat").to_string();
        let active = s.surface == surface;
        strip = strip.child(
            el().key(format!("rail-{i}"))
                .role("button")
                .label(if surface == "synbot" { "Mates".to_string() } else { surface.clone() })
                .size(36.0, 36.0)
                .center()
                .radius(10.0)
                .fill(if active { pill_bg } else { Color::TRANSPARENT })
                .hover_fill(pill_bg)
                .hover_motion(motion::hover_in(), motion::hover_out())
                .press_scale(0.95)
                .press_motion(motion::press_in(), motion::press_out())
                .child(rune::icon(*ic, 20.0).color(if active { k.c.text_base } else { k.c.text_muted }))
                .child(if surface == "automations" && any_auto_running {
                    // upstream: coral activity dot only when an automation is actively running
                    el().key("rail-auto-dot")
                        .pin(None, Some(5.0), Some(5.0), None)
                        .w(5.0)
                        .h(5.0)
                        .radius(9999.0)
                        .fill(crate::theme::c(if s.ui_dark_theme() { "#f2612d" } else { "#c74614" }))
                        .into()
                } else {
                    el().key("rail-no-dot").w(0.0).h(0.0).into()
                })
                .on_press(move |s: &mut ShellState| {
                    if surface == "spaces" {
                        // upstream: spaces is a sidebar lens, not a surface — the
                        // chat surface stays while the sidebar groups by space.
                        s.sidebar_mode = if s.sidebar_mode == "spaces" { "home".into() } else { "spaces".into() };
                        s.surface = "chat".into();
                    } else if surface == "more" {
                        // upstream: the rail "…" opens a popover menu (studio entry,
                        // space/project pin toggles, customize) — not a surface.
                        s.more_menu_open = !s.more_menu_open;
                    } else {
                        s.sidebar_mode = "home".into();
                        s.surface = surface.clone();
                        if surface == "inbox" || surface == "synbot" {
                            crate::commands::send(crate::commands::ShellCommand::FetchRecap);
                        }
                        if surface == "synbot" && !crate::mates_intro_seen() && !s.account_state.is_empty() && s.account_state != "signed-out" {
                            s.mates_intro_open = true;
                        }
                        if surface == "tasks" || surface == "inbox" {
                            crate::commands::send(crate::commands::ShellCommand::FetchTodos);
                        }
                        if surface == "automations" {
                            crate::commands::send(crate::commands::ShellCommand::FetchAutomations);
                        }
                        if surface == "codereview" || surface == "inbox" {
                            crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                        }
                        if surface == "inbox" {
                            crate::commands::send(crate::commands::ShellCommand::FetchAutomations);
                        }
                        s.more_menu_open = false;
                    }
                }),
        );
    }
    // upstream: items pinned in the "…" menu join the rail (spaces lens or project entries).
    for pin in s.rail_pins.clone() {
        if let Some(pid) = pin.strip_prefix("project:") {
            let pname = s.projects.iter().find(|p| p.id == pid).map(|p| p.name.clone()).unwrap_or_else(|| pid.to_string());
            let initial = pname.chars().next().unwrap_or('?').to_uppercase().to_string();
            strip = strip.child(
                el().key(format!("rail-pin-{pid}"))
                    .role("button")
                    .label(pname.clone())
                    .size(36.0, 36.0)
                    .center()
                    .radius(8.0)
                    .child(
                        el().key(format!("rail-pin-badge-{pid}"))
                            .size(18.0, 18.0)
                            .center()
                            .radius(5.0)
                            .fill(k.c.layer_02)
                            .child(text(initial).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                    )
                    .on_press(move |s: &mut ShellState| {
                        s.surface = "chat".into();
                        s.sidebar_mode = "home".into();
                        s.more_menu_open = false;
                    }),
            );
        } else if pin == "spaces" {
            // spaces pin keeps the lens entry visible even if the fixed order changes; no-op here.
        }
    }
    strip = strip.child(el().key("rail-spacer").grow(1.0));
    let bottom: [&'static rune::Icon; 2] = [
        &rune_theme_opencode::icons::HELP,
        &crate::central_icons::CI_USER,
    ];
    for (i, ic) in bottom.iter().enumerate() {
        strip = strip.child(
            el().key(format!("rail-bottom-{i}"))
                .role("button")
                .size(36.0, 36.0)
                .center()
                .radius(8.0)
                .on_press(move |s: &mut ShellState| {
                    if i == 1 {
                        s.account_popover_open = !s.account_popover_open;
                        s.more_menu_open = false;
                    }
                })
                .child(rune::icon(*ic, 15.0).color(k.c.text_faint)),
        );
    }
    if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("rail-vibrant", 50.0, s.ui_dark_theme(), [0.0; 4], strip)
    } else {
        strip
    }
}

fn account_popover(s: &ShellState, k: &Kit) -> El {
    if !s.account_popover_open {
        return el().key("account-popover-none");
    }
    let panel = motion::popover_motion(
        col().key("account-popover")
            .w(280.0)
            .radius(12.0)
            .fill(k.c.layer_01.alpha(0.72))
            .border(1.0, k.c.border_base)
            .child(
                col().key("account-popover-head").px(14.0).pt(14.0).pb(10.0).gap(4.0)
                    .child(text("You're in local mode".to_string()).font(type_::LABEL).color(k.c.text_base))
                    .child(
                        text("Sign in to sync your profile and workspace across devices.".to_string())
                            .w(250.0)
                            .wrap()
                            .font(type_::MONO_CAPTION)
                            .color(k.c.text_muted),
                    )
                    .child(
                        el().key("account-signin").role("button").label("Sign in").w_full().mt(8.0).py(7.0).center().radius(8.0)
                            .fill(k.c.text_base)
                            .press_scale(0.98)
                            .press_motion(motion::press_in(), motion::press_out())
                            .child(text("Sign in".to_string()).font(type_::LABEL).color(k.c.bg_base))
                            .on_press(|s: &mut ShellState| {
                                s.account_popover_open = false;
                                crate::commands::send(crate::commands::ShellCommand::SignInSso("google".to_string()));
                            }),
                    ),
            )
            .child(if s.account_state != "signed-out" && s.billing_status == "loaded" && s.billing_available {
                let offer_alto = s.billing_access != "granted";
                motion::interactive_row(
                    row().key(if offer_alto { "account-upgrade-row" } else { "account-usage-row" })
                        .role("button")
                        .label(if offer_alto { "Upgrade to Alto" } else { "Usage" })
                        .w_full().px(14.0).py(9.0).gap(8.0).items_center()
                        .child(rune::icon(if offer_alto { &crate::central_icons::CI_ARROW_UP_CIRCLE } else { &crate::central_icons::CI_GAUGE }, 13.0).color(k.c.text_muted))
                        .child(text(if offer_alto { "Upgrade to Alto" } else { "Usage" }.to_string()).font(type_::LABEL).color(k.c.text_base)),
                    k.c.layer_02,
                )
                .on_press(|s: &mut ShellState| {
                    s.account_popover_open = false;
                    s.surface = "settings".into();
                    s.settings_section = "usage".into();
                })
                .into()
            } else {
                el().key("account-usage-none").w(0.0).h(0.0).into()
            })
            .child(el().key("account-popover-sep").w_full().h(1.0).fill(k.c.border_base))
            .child(
                motion::interactive_row(
                    row().key("account-settings-row").role("button").label("Settings").w_full().px(14.0).py(9.0).gap(8.0).items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::SETTINGS_GEAR, 13.0).color(k.c.text_muted))
                        .child(text("Settings".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .child(el().key("account-settings-spacer").grow(1.0))
                        .child(text(platform_shortcut_label("\u{2318},", "Ctrl+,").to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint)),
                    k.c.layer_02,
                )
                .on_press(|s: &mut ShellState| open_settings_surface(s)),
            ),
    );
    rune_kit::popover::anchored(k, panel, "rail-bottom-1", rune_kit::Placement::TopStart, 6.0)
}

// upstream display face: Cal Sans (embedded), used for the wordmark, panel titles
// and empty-state titles. single-weight cut — pair with normal weight per upstream note.
fn display_font(size: f32) -> rune::TextStyle {
    rune::TextStyle::new(size, 400.0).family(rune::Family::Named("Cal Sans"))
}

// upstream EmptyChatBackdrop "temple" ported exactly: the scene jpeg dithered
// per-cell through the upstream pipeline (hero_scene.rs). upstream measures the
// pane in the DOM and regenerates on resize; here the canvas is regenerated at the
// pane size quantized up to 64px steps (cached per step, replaced in place so live
// viewers wake) — a fixed-size canvas left the window bottom undithered on tall
// windows. quiet zones sit behind the hero text, the sponsor banner and the
// composer, approximating the upstream DOM-measured rects.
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
    // quiet zones (pane-relative logical px): hero text block, banner, composer card.
    // horizontally centered on the true pane, vertically proportional so they track
    // the centered hero content and the bottom composer at any window height.
    let zones = vec![
        hero_scene::QuietZone { left: pane_w / 2.0 - 180.0, top: 0.0, right: pane_w / 2.0 + 180.0, bottom: 70.0 },
        hero_scene::QuietZone { left: pane_w / 2.0 - 368.0, top: h * 0.5 - 80.0, right: pane_w / 2.0 + 368.0, bottom: h * 0.5 + 80.0 },
        hero_scene::QuietZone { left: pane_w / 2.0 - 380.0, top: h - 210.0, right: pane_w / 2.0 + 380.0, bottom: h - 20.0 },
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

fn hero(s: &ShellState, _k: &Kit, win_w: f32, win_h: f32, env_scale: f32) -> El {
    // upstream empty-state: full-bleed dithered temple backdrop, centered logo
    // glyph + project-aware prompt.
    // upstream: the prompt names the active workspace project — pseudo-projects
    // (kind "chat"/"group" backing threads and bots) never qualify.
    let project = s.projects.iter().find(|p| p.kind == "project").map(|p| p.name.clone());
    let question = match project.as_deref() {
        Some(name) if !name.is_empty() => format!("What should we do in {name}?"),
        _ => "What should we work on?".to_string(),
    };
    let mut out = col().key("hero")
        .grow(1.0)
        .w_full();
    if s.appearance_bg_style != 2 && !terminal_workspace_terminal_tab_active(s) {
        out = out.child(
            el().key("hero-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .opacity(s.appearance_bg_intensity as f32 / 100.0)
                // pane = window minus rail (51) and sidebar (256 when shown), below the
                // 44px chrome strip, flush with the window bottom.
                .pixels_fit(
                    &hero_pixels(
                        (win_w - 51.0 - if s.sidebar_hidden { 0.0 } else { 256.0 }) as f64,
                        (win_h - 44.0) as f64,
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
                        .color(if s.ui_dark_theme() { crate::theme::c("#fcfcfc") } else { crate::theme::c("#171717") }),
                )
                .child(el().key("hero-gap").h(16.0))
                .child(
                    // upstream h2: text-[30px] font-normal leading-[1.15] tracking tight
                    text(question)
                        .font(rune::TextStyle::new(30.0, 400.0).lh(34.5).tracking(-0.45))
                        .color(if s.ui_dark_theme() { crate::theme::c("#fcfcfc") } else { crate::theme::c("#171717") }),
                ),
        )
        // upstream: the dither is full-bleed — the composer floats over it.
        .child(crate::composer::composer_wrap(s, &crate::theme::of(s.ui_dark_theme())))
}

#[derive(Clone, Copy)]
enum WinCaption {
    Minimize,
    Maximize,
    Close,
}

fn win_quad(x: f32, y: f32, w: f32, h: f32, pt: f32) -> Vec<[f32; 2]> {
    vec![
        [x * pt, y * pt],
        [(x + w) * pt, y * pt],
        [(x + w) * pt, (y + h) * pt],
        [x * pt, (y + h) * pt],
    ]
}

fn win_rounded([l, t, r, b]: [f32; 4], radii: [f32; 4], pt: f32) -> Vec<[f32; 2]> {
    let corners = [
        ([l, t], radii[0], 180.0),
        ([r, t], radii[1], 270.0),
        ([r, b], radii[2], 0.0),
        ([l, b], radii[3], 90.0),
    ];
    corners.iter().flat_map(|&([x, y], radius, start)| {
        let (dx, dy) = match start as i32 {
            180 => (1.0, 1.0),
            270 => (-1.0, 1.0),
            0 => (-1.0, -1.0),
            _ => (1.0, -1.0),
        };
        let centre = [x + dx * radius, y + dy * radius];
        let steps = if radius > 0.0 { 4 } else { 0 };
        (0..=steps).map(move |i| {
            let a = (start + 90.0 * i as f32 / steps.max(1) as f32).to_radians();
            [
                (centre[0] + radius * a.cos()) * pt,
                (centre[1] + radius * a.sin()) * pt,
            ]
        })
    }).collect()
}

fn win_restore_shape(g: f32, stroke: f32, scale: f32, ink: rune::Color) -> rune::Shape {
    let pt = 1.0 / scale;
    let sep = 2.0 * scale;
    let r = (1.5 * scale).floor();
    let half = stroke / 2.0;
    let front = [half, sep + half, g - sep - half, g - half];
    let behind = [front[0] + sep, front[1] - sep, front[2] + sep, front[3] - sep];
    let back = win_rounded(behind, [r, 2.0 * r, r, r], pt);
    let clear = |p: &[f32; 2]| p[1] < (front[1] - half) * pt || p[0] > (front[2] + half) * pt;
    let visible: Vec<[f32; 2]> = back.into_iter().filter(clear).collect();
    rune::Shape::new()
        .stroke_with(win_rounded(front, [r; 4], pt), true, stroke * pt, rune::LineCap::Round, ink)
        .stroke_with(visible, false, stroke * pt, rune::LineCap::Round, ink)
}

fn win_caption_shape(button: WinCaption, maximized: bool, ink: rune::Color, scale: f32) -> (rune::Shape, f32, f32) {
    let g = (10.0 * scale).round();
    let stroke = scale.round().max(1.0);
    let pt = 1.0 / scale;
    let shape = match button {
        WinCaption::Minimize => {
            let top = (g / 2.0).floor();
            rune::Shape::new().fill(win_quad(0.0, top, g, stroke, pt), ink)
        }
        WinCaption::Maximize if maximized => win_restore_shape(g, stroke, scale, ink),
        WinCaption::Maximize => {
            let r = (1.5 * scale).floor();
            rune::Shape::new().stroke_with(
                win_rounded(
                    [stroke / 2.0, stroke / 2.0, g - stroke / 2.0, g - stroke / 2.0],
                    [r; 4],
                    pt,
                ),
                true,
                stroke * pt,
                rune::LineCap::Round,
                ink,
            )
        }
        WinCaption::Close => {
            let scaled = |p: [f32; 2]| [p[0] * pt, p[1] * pt];
            rune::Shape::new()
                .line(scaled([0.0, 0.0]), scaled([g, g]), stroke * pt * 1.05, rune::LineCap::Butt, ink)
                .line(scaled([g, 0.0]), scaled([0.0, g]), stroke * pt * 1.05, rune::LineCap::Butt, ink)
        }
    };
    (shape, g, pt)
}

fn win_caption_symbol(
    button: WinCaption,
    maximized: bool,
    ink: rune::Color,
    scale: f32,
    hover_layer: bool,
) -> El {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let (shape, g, pt) = win_caption_shape(button, maximized, ink, scale);
    let (bw, bh) = ((46.0 * scale).round(), (44.0 * scale).round());
    let (x, y) = (((bw - g) / 2.0).floor(), ((bh - g) / 2.0).floor());
    let layer = el().absolute(x * pt, y * pt).size(g * pt, g * pt).shape(shape).a11y_hidden();
    if hover_layer {
        layer.group_opacity(0.0, 1.0)
    } else if matches!(button, WinCaption::Close) {
        layer.group_opacity(1.0, 0.0)
    } else {
        layer
    }
}

fn win_caption_button(
    key: &'static str,
    label: &'static str,
    button: WinCaption,
    maximized: bool,
    symbol: rune::Color,
    scale: f32,
    action: fn(&mut rune::Tx),
) -> El {
    let close = matches!(button, WinCaption::Close);
    let hover = if close {
        crate::theme::c("#e81123")
    } else {
        symbol.alpha(symbol.a * (0x1A as f32 / 255.0))
    };
    let press = if close {
        crate::theme::c("#e81123").alpha(0x98 as f32 / 255.0)
    } else {
        symbol.alpha(symbol.a * (0x33 as f32 / 255.0))
    };
    let normal = win_caption_symbol(button, maximized, symbol, scale, false);
    let face = el().key(key)
        .role("button")
        .label(label)
        .w(46.0)
        .h_full()
        .hover_group()
        .hover_fill(hover)
        .press_fill(press)
        .child(normal);
    let face = if close {
        face.child(win_caption_symbol(button, maximized, rune::Color::WHITE, scale, true))
    } else {
        face
    };
    face.on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| action(tx))
}

pub(crate) fn windows_caption_buttons(symbol: rune::Color, maximized: bool, scale: f32) -> El {
    row().key("window-caption-buttons")
        .w(138.0)
        .h_full()
        .child(win_caption_button("rune-caption-minimize", "Minimize", WinCaption::Minimize, maximized, symbol, scale, |tx| tx.minimize()))
        .child(win_caption_button("rune-caption-maximize", if maximized { "Restore" } else { "Maximize" }, WinCaption::Maximize, maximized, symbol, scale, |tx| tx.toggle_maximized()))
        .child(win_caption_button("rune-caption-close", "Close", WinCaption::Close, maximized, symbol, scale, |tx| tx.close_window()))
}

fn windows_resize_edge(key: &'static str, edge: rune::ResizeEdge, left: Option<f32>, top: Option<f32>, right: Option<f32>, bottom: Option<f32>, w: Option<f32>, h: Option<f32>) -> El {
    let mut strip = el().key(key).pin(left, top, right, bottom).window_resize(edge).a11y_hidden();
    if let Some(w) = w {
        strip = strip.w(w);
    }
    if let Some(h) = h {
        strip = strip.h(h);
    }
    strip
}

fn windows_resize_edges() -> Vec<El> {
    const EDGE: f32 = 6.0;
    const CORNER: f32 = 12.0;
    vec![
        windows_resize_edge("resize-n", rune::ResizeEdge::North, Some(CORNER), Some(0.0), Some(CORNER), None, None, Some(EDGE)),
        windows_resize_edge("resize-s", rune::ResizeEdge::South, Some(CORNER), None, Some(CORNER), Some(0.0), None, Some(EDGE)),
        windows_resize_edge("resize-w", rune::ResizeEdge::West, Some(0.0), Some(CORNER), None, Some(CORNER), Some(EDGE), None),
        windows_resize_edge("resize-e", rune::ResizeEdge::East, None, Some(CORNER), Some(0.0), Some(CORNER), Some(EDGE), None),
        windows_resize_edge("resize-nw", rune::ResizeEdge::NorthWest, Some(0.0), Some(0.0), None, None, Some(CORNER), Some(CORNER)),
        windows_resize_edge("resize-ne", rune::ResizeEdge::NorthEast, None, Some(0.0), Some(0.0), None, Some(CORNER), Some(CORNER)),
        windows_resize_edge("resize-sw", rune::ResizeEdge::SouthWest, Some(0.0), None, None, Some(0.0), Some(CORNER), Some(CORNER)),
        windows_resize_edge("resize-se", rune::ResizeEdge::SouthEast, None, None, Some(0.0), Some(0.0), Some(CORNER), Some(CORNER)),
    ]
}

fn windows_frame_root(root: El, symbol: rune::Color, maximized: bool, scale: f32) -> El {
    let frame = el().key("windows-frame-hitboxes").w_full().h_full().child(root);
    let frame = if maximized {
        frame
    } else {
        frame.children(windows_resize_edges())
    };
    let frame = frame.child(
        el().key("windows-caption-overlay")
            .pin(None, Some(0.0), Some(0.0), None)
            .w(138.0)
            .h(44.0)
            .child(windows_caption_buttons(symbol, maximized, scale)),
    );
    let radius = if maximized { 0.0 } else { 8.0 };
    let frame = frame.corners([radius; 4]).clip_rounded(radius);
    if maximized {
        frame
    } else {
        frame.border(1.0, symbol.alpha(symbol.a * 0.29))
    }
}

fn frame_root_for_platform(root: El, symbol: rune::Color, maximized: bool, scale: f32) -> El {
    let root = root.chain_on_layout_tx(|s: &mut ShellState, [_, _, w, h], _tx: &mut rune::Tx| {
        if (s.window_viewport_size[0] - w).abs() > 0.5 || (s.window_viewport_size[1] - h).abs() > 0.5 {
            s.window_viewport_size = [w, h];
        }
    });
    if cfg!(target_os = "windows") {
        windows_frame_root(root, symbol, maximized, scale)
    } else {
        root
    }
}

fn tab_bar(s: &ShellState, k: &Kit, caption_trailing: f32) -> El {
    // upstream full-width 44px chrome strip: sidebar toggle centered over the 50px rail,
    // 240px drag region + 1px hairline above the chat sidebar, then thread tabs / `+`
    // and right-aligned bottom/right dock toggles.
    let bar_bg = crate::theme::c(if s.ui_dark_theme() { "#141515" } else { "#f9f9fa" });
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
                .size(28.0, 28.0)
                .center()
                .radius(6.0)
                .child(rune::icon(&crate::central_icons::CI_SIDEBAR_LEFT, 16.0).color(if s.ui_dark_theme() { crate::theme::c("#707070") } else { k.c.text_muted }))
                .on_press(|s: &mut ShellState| {
                    s.sidebar_hidden = !s.sidebar_hidden;
                }),
        );
    let left_w = if s.surface == "chat" && !s.sidebar_hidden {
        306.0
    } else if s.surface == "settings" {
        270.0
    } else {
        (traffic_pad + 32.0).max(51.0)
    };
    let mut left_strip = row().key("tab-bar-left")
        .w(left_w)
        .h_full()
        .items_center()
        .child(left_toggle);
    if s.surface == "chat" && !s.sidebar_hidden {
        left_strip = left_strip
            .child(el().key("tab-sidebar-spacer").grow(1.0))
            .child(
                el().key("tab-sidebar-divider")
                    .w(1.0)
                    .h(16.0)
                    .fill(k.c.border_base),
            );
    } else if s.surface == "settings" {
        left_strip = left_strip.child(el().key("tab-settings-spacer").grow(1.0));
    }
    let left_el = if vibrant {
        wrap_vibrant_sidebar("tab-bar-vibrant", left_w, s.ui_dark_theme(), [0.0; 4], left_strip)
    } else {
        left_strip.fill(bar_bg)
    };
    let mut bar = row().key("tab-bar-right")
        .grow(1.0)
        .h_full()
        .pl(if s.surface == "chat" && !s.sidebar_hidden { 8.0 } else { 4.0 })
        .pr(if cfg!(target_os = "windows") {
            138.0
        } else if caption_trailing > 0.0 {
            caption_trailing
        } else {
            12.0
        })
        .gap(4.0)
        .items_center()
        .fill(bar_bg);
    if s.surface == "design" {
        // upstream /canvas: the chrome row carries the palette glyph + bold title
        bar = bar.child(
            row().key("design-chrome-title")
                .gap(7.0)
                .items_center()
                .child(rune::icon(&crate::central_icons::CI_COLOR_PALETTE, 13.0).color(k.c.text_base))
                .child(text("Synara Design".to_string()).font(type_::TITLE).color(k.c.text_base)),
        );
    }
    if s.surface == "synbot" {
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
                .child(text("SynMate".to_string()).font(type_::LABEL).color(k.c.text_base)),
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
                            text(t.title.clone()).font(type_::LABEL).color(k.c.text_base).truncate(),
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
                                s.selected_thread = None;
                                s.messages.clear();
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
            .label("New thread")
            .size(24.0, 24.0)
            .center()
            .child(text("+".to_string()).font(type_::BODY).color(k.c.text_muted))
            .on_press(|_s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::NewThread);
            }),
    );
    }
    bar = bar.child(el().key("tab-spacer").grow(1.0));
    if s.surface == "tasks" {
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
                        .fill(if s.tasks_view == "list" { k.c.layer_02 } else { crate::theme::c("#000000").alpha(0.0) })
                        .child(text("List".to_string()).font(type_::LABEL).color(if s.tasks_view == "list" { k.c.text_base } else { k.c.text_muted }))
                        .on_press(|s: &mut ShellState| {
                            s.tasks_view = "list".to_string();
                        }),
                )
                .child(
                    el().key("tasks-view-kanban")
                        .role("button")
                        .label("Kanban view")
                        .px(10.0)
                        .py(4.0)
                        .radius(6.0)
                        .fill(if s.tasks_view == "kanban" { k.c.layer_02 } else { crate::theme::c("#000000").alpha(0.0) })
                        .child(text("Kanban".to_string()).font(type_::LABEL).color(if s.tasks_view == "kanban" { k.c.text_base } else { k.c.text_muted }))
                        .on_press(|s: &mut ShellState| {
                            s.tasks_view = "kanban".to_string();
                        }),
                ),
        );
    }
    if s.surface == "synbot" {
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
                    s.picker_open = !s.picker_open;
                    if s.picker_open {
                        crate::picker::prepare_open(s);
                        crate::picker::reveal_active_tab(s, tx);
                    }
                })
                .child(
                    row().key("synbot-model-chip-row")
                        .gap(5.0)
                        .items_center()
                        .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 13.0).color(k.c.text_muted))
                        .child(text("Adaptive".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted)),
                ),
        );
    }
    // upstream top-right cluster: bottom & right panel toggles on chat/synbot surfaces.
    if s.surface == "chat" || s.surface == "synbot" {
        let icons: [&'static rune::Icon; 2] = [
            &crate::central_icons::CI_SIDEBAR_BOTTOM,
            &crate::central_icons::CI_SIDEBAR_RIGHT,
        ];
        let right_icon_color = if s.ui_dark_theme() { crate::theme::c("#9f9f9f") } else { k.c.text_muted };
        for (i, ic) in icons.iter().enumerate() {
            let toggle = i == 1;
            bar = bar.child(
                el().key(format!("tab-right-{i}"))
                    .role("button")
                    .label(if toggle { "Toggle environment panel" } else { "Toggle dock panel" })
                    .size(28.0, 28.0)
                    .center()
                    .radius(6.0)
                    .child(rune::icon(*ic, 16.0).color(right_icon_color))
                    .on_press(move |s: &mut ShellState| {
                        if toggle {
                            s.env_panel_open = !s.env_panel_open;
                        } else if s.dock_panes.is_empty() {
                            s.dock_panes = vec!["browser".to_string(), "terminal".to_string()];
                            s.dock_active = "browser".to_string();
                        } else {
                            s.dock_panes.clear();
                            s.dock_active.clear();
                        }
                    }),
            );
        }
    }
    row().key("tab-bar")
        .w_full()
        .h(44.0)
        .window_drag()
        .child(left_el)
        .child(bar)
}

fn user_bubble_fill(dark: bool) -> Color {
    // upstream: --app-user-message-background = chatCodeSurface — white 7% in dark,
    // ≈ #f7f7f7 in light (measured on the upstream light-thread capture).
    if dark {
        crate::theme::c("#ffffff").alpha(0.07)
    } else {
        crate::theme::c("#000000").alpha(0.035)
    }
}

// upstream: an inline work block shows at most 4 rows; the rest fold behind a
// muted "more tool calls (N)" toggle that flips to "Show less" when expanded.
fn tool_kind_group(tool_name: &str) -> String {
    let t = tool_name.to_lowercase();
    if t.contains("shell") || t.contains("bash") || t.contains("terminal") || t.contains("command") || t.contains("exec") {
        "shell".to_string()
    } else if t.contains("read") {
        "read".to_string()
    } else if t.contains("write") || t.contains("edit") {
        "write".to_string()
    } else {
        t
    }
}

fn phase_summary(s: &crate::state::ShellState, group: &[usize]) -> String {
    // upstream live phrasing: "Ran 1 command, searched once" — first segment
    // capitalized, the rest lowercase, kind counts joined with commas.
    let mut counts: Vec<(String, usize)> = Vec::new();
    for &ti in group {
        let kind = tool_kind_group(&s.tools[ti].tool_name);
        if let Some(entry) = counts.iter_mut().find(|(k, _)| *k == kind) {
            entry.1 += 1;
        } else {
            counts.push((kind, 1));
        }
    }
    let seg = |kind: &str, n: usize, first: bool| -> String {
        let pl = if n == 1 { "" } else { "s" };
        match kind {
            "shell" | "bash" | "terminal" | "command" => format!("{} {} command{}", if first { "Ran" } else { "ran" }, n, pl),
            "read" | "file_read" | "read_file" => format!("{} {} file{}", if first { "Read" } else { "read" }, n, pl),
            "write" | "edit" | "file_write" | "write_file" => format!("{} {} file{}", if first { "Edited" } else { "edited" }, n, pl),
            "search" | "grep" | "glob" => {
                if n == 1 {
                    format!("{} once", if first { "Searched" } else { "searched" })
                } else {
                    format!("{} {} times", if first { "Searched" } else { "searched" }, n)
                }
            }
            _ => format!("{} tool call{}", n, pl),
        }
    };
    counts
        .iter()
        .enumerate()
        .map(|(i, (kind, n))| seg(kind, *n, i == 0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn emit_tool_batch(mut list: El, s: &crate::state::ShellState, k: &Kit, batch: &[usize]) -> El {
    // upstream live: the turn's tools collapse into phase summary rows
    // ("Ran 1 command, searched once ›"); expanding a phase shows the individual
    // rows. At most 4 rows render inline; the rest fold behind "more tool calls (N)".
    let total_rows = batch.len();
    let fold_key = format!("fold-{}", batch[0]);
    let unfolded = s.expanded_tool.as_deref() == Some(fold_key.as_str());
    let inline_budget = if unfolded { total_rows + 1 } else { 4usize };
    let mut rows_emitted = 0usize;

    // one contiguous phase per batch segment (phases split on intermediate
    // assistant messages upstream; the shell model treats the batch as one phase).
    let gkey = format!("tg-{}", batch[0]);
    let open = s.expanded_group.as_deref() == Some(gkey.as_str());
    let summary = phase_summary(s, batch);
    let gk = gkey.clone();
    let chev = if open { "\u{2304}" } else { "\u{203a}" };
    let grow = row().key(format!("{gkey}-row"))
        .py(2.0)
        .items_center()
        .gap(6.0)
        .child(
            el().w(16.0).h(16.0).justify_center().items_center().child(
                rune::icon(&rune_theme_opencode::icons::TERMINAL, 14.0).color(k.c.text_muted),
            ),
        )
        .child(text(summary.clone()).font(type_::LABEL).color(k.c.text_muted))
        .child(text(chev.to_string()).font(type_::LABEL).color(k.c.text_faint));
    list = list.child(
        el().key(gkey.clone())
            .role("button")
            .label(summary.clone())
            .on_press(move |s: &mut crate::state::ShellState| {
                if s.expanded_group.as_deref() == Some(gk.as_str()) {
                    s.expanded_group = None;
                } else {
                    s.expanded_group = Some(gk.clone());
                }
            })
            .child(grow),
    );
    rows_emitted += 1;

    if open {
        for &ti in batch {
            if rows_emitted >= inline_budget {
                break;
            }
            rows_emitted += 1;
            list = list.child(tool_row(&s.tools[ti], k, 1000 + ti, s));
        }
    }

    // edited-file rows render whether or not the phase is expanded, matching
    // upstream inlineEditedFilesFromTurnSummary.
    for &ti in batch {
        let tl = &s.tools[ti];
        if !(tl.tool_name.contains("edit") || tl.tool_name.contains("write")) {
            continue;
        }
        let path = if !tl.label.is_empty() { tl.label.clone() } else { tl.command.clone() };
        if path.is_empty() {
            continue;
        }
        let mut adds: Option<String> = None;
        let mut dels: Option<String> = None;
        for tok in tl.output.split_whitespace() {
            if let Some(n) = tok.strip_prefix('+') {
                if n.chars().all(|c| c.is_ascii_digit()) { adds = Some(n.to_string()); }
            }
            if let Some(n) = tok.strip_prefix('-') {
                if n.chars().all(|c| c.is_ascii_digit()) { dels = Some(n.to_string()); }
            }
        }
        let mut fr = row().key(format!("efile-{ti}"))
            .py(6.0)
            .pl(12.0)
            .pr(8.0)
            .items_center()
            .gap(8.0)
            .child(
                rune::icon(&crate::central_icons::CI_FILE_READ, 16.0)
                    .color(k.c.text_base),
            )
            .child(
                text(path)
                    .font(type_::LABEL)
                    .color(k.c.text_base)
                    .truncate(),
            );
        if let (Some(a), Some(d)) = (adds, dels) {
            fr = fr.child(text(format!("+{a}")).font(type_::LABEL).color(crate::theme::c("#00a240")))
                   .child(text(format!("\u{2212}{d}")).font(type_::LABEL).color(crate::theme::c("#e5534b")));
        }
        list = list.child(fr);
    }

    let hidden = if open { total_rows.saturating_sub(rows_emitted) } else { 0 };
    if hidden > 0 || unfolded {
        let flabel = if unfolded {
            "Show less".to_string()
        } else {
            format!("more tool calls ({hidden})")
        };
        let fk = fold_key.clone();
        list = list.child(
            el().key(fold_key.clone())
                .role("button")
                .label(flabel.clone())
                .on_press(move |s: &mut crate::state::ShellState| {
                    if s.expanded_tool.as_deref() == Some(fk.as_str()) {
                        s.expanded_tool = None;
                    } else {
                        s.expanded_tool = Some(fk.clone());
                    }
                })
                .child(
                    row().key(format!("{fold_key}-row"))
                        .py(2.0)
                        .items_center()
                        .gap(6.0)
                        .child(text(flabel).font(type_::LABEL).color(k.c.text_faint)),
                ),
        );
    }
    list
}

fn tool_row(tl: &crate::state::ToolRow, k: &Kit, i: usize, s: &crate::state::ShellState) -> El {
    tool_row_density(tl, k, i, s, true)
}

fn tool_row_density(tl: &crate::state::ToolRow, k: &Kit, i: usize, s: &crate::state::ShellState, compact: bool) -> El {
    // upstream work rows: compact single line — small glyph + truncated sentence,
    // muted; in-progress rows read as the working state, failures tint destructive.
    let failed = tl.status == "failed";
    let working = tl.status == "inProgress";
    // upstream commandRowDisplay: read-only commands read "Read <targets>",
    // anything else "Ran <literal>" ("Reading"/"Running" while in flight).
    let label = if !tl.command.is_empty() {
        let cmd = tl.command.trim().to_string();
        let first = cmd.split_whitespace().next().unwrap_or("");
        let base = std::path::Path::new(first)
            .file_name()
            .and_then(|f| f.to_str())
            .unwrap_or(first);
        let read_tools = ["cat", "nl", "head", "tail", "less", "more"];
        let simple = !cmd.contains('|') && !cmd.contains('>') && !cmd.contains("&&") && !cmd.contains(';');
        if simple && read_tools.contains(&base) {
            let targets: Vec<&str> = cmd
                .split_whitespace()
                .skip(1)
                .filter(|a| !a.starts_with('-'))
                .collect();
            let obj = if targets.is_empty() { cmd.clone() } else { targets.join(", ") };
            format!("{} {}", if working { "Reading" } else { "Read" }, obj)
        } else {
            format!("{} {}", if working { "Running" } else { "Ran" }, cmd)
        }
    } else if !tl.label.is_empty() {
        tl.label.clone()
    } else {
        tl.tool_name.clone()
    };
    // upstream kind order: file-read / search / terminal / pencil / web / agent glyphs.
    let kind_icon: &rune::Icon = if tl.tool_name.contains("read") || tl.tool_name.contains("file_read") {
        &crate::central_icons::CI_FILE_READ
    } else if tl.tool_name.contains("edit") || tl.tool_name.contains("write") {
        &crate::central_icons::CI_PENCIL
    } else if tl.tool_name.contains("search") {
        &rune_theme_opencode::icons::MAGNIFYING_GLASS
    } else {
        &rune_theme_opencode::icons::TERMINAL
    };
    let mut label_text = label;
    if failed {
        label_text = format!("{} · Failed", label_text);
    }
    let label = label_text;
    let mut r = row().key(format!("tool-{i}"))
        .gap(if compact { 6.0 } else { 8.0 })
        .items_center()
        .py(if compact { 2.0 } else { 4.0 })
        .child(
            el().w(if compact { 16.0 } else { 20.0 }).h(if compact { 16.0 } else { 20.0 }).justify_center().items_center().child(
                rune::icon(kind_icon, if compact { 14.0 } else { 16.0 })
                    .color(if failed { crate::theme::c("#e5534b") } else { k.c.text_muted }),
            ),
        )
        .child(
            text(label)
                .font(type_::BODY)
                .color(if failed {
                    crate::theme::c("#e5534b")
                } else if working {
                    k.c.text_base
                } else {
                    k.c.text_muted
                })
                .truncate(),
        );
    if working {
        r = r.child(
            text("\u{2026}".to_string())
                .font(type_::BODY)
                .color(k.c.text_muted),
        );
    }
    // upstream DisclosureChevron inline after the label when details exist
    if !tl.output.is_empty() {
        let open = s.expanded_tool.as_deref() == Some(tl.tool_call_id.as_str());
        r = r.child(
            text(if open { "⌄" } else { "›" }.to_string())
                .font(type_::LABEL)
                .color(k.c.text_faint),
        );
    }
    let expanded = s.expanded_tool.as_deref() == Some(tl.tool_call_id.as_str()) && !tl.output.is_empty();
    let tcid = tl.tool_call_id.clone();
    let mut wrap = col().key(format!("tool-wrap-{i}")).w_full().child(
        el().key(format!("toolbtn-{i}"))
            .role("button")
            .label(format!("tool call {i}"))
            .on_press(move |s: &mut crate::state::ShellState| {
                if s.expanded_tool.as_deref() == Some(tcid.as_str()) {
                    s.expanded_tool = None;
                } else {
                    s.expanded_tool = Some(tcid.clone());
                }
            })
            .child(r),
    );
    if expanded {
        let out: String = tl.output.chars().take(2000).collect();
        // upstream expanded tool detail: rounded terminal card — "bash" header
        // with copy affordance, "$ <command>" line, then mono output.
        let cmd_line = if tl.command.is_empty() { tl.label.clone() } else { tl.command.clone() };
        wrap = wrap.child(
            col().key(format!("toolout-{i}"))
                .my(6.0)
                .border(1.0, crate::theme::of(s.ui_dark_theme()).border)
                .radius(10.0)
                .child(
                    row().key(format!("toolout-{i}-hd"))
                        .px(10.0)
                        .py(4.0)
                        .items_center()
                        .child(
                            text("bash".to_string())
                                .font(type_::LABEL)
                                .color(k.c.text_faint),
                        )
                        .child(el().w_full())
                        .child({
                            let copy_out: String = tl.output.chars().take(2000).collect();
                            el().key(format!("toolout-{i}-copy"))
                                .role("button")
                                .label("Copy output")
                                .size(16.0, 16.0)
                                .center()
                                .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                                    tx.copy(copy_out.clone());
                                })
                                .child(
                                    rune::icon(&rune_theme_opencode::icons::COPY, 11.0)
                                        .color(k.c.text_faint),
                                )
                        }),
                )
                .child(
                    col().key(format!("toolout-{i}-bd"))
                        .px(9.6)
                        .py(8.0)
                        .child(
                            row().key(format!("toolout-{i}-cmd"))
                                .gap(6.0)
                                .child(text("$".to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint))
                                .child(text(cmd_line).font(type_::MONO_CAPTION).color(k.c.text_base).wrap()),
                        )
                        .child({
                            let (clean, spans) = ansi_rich(&out, k.c.text_muted);
                            rune::rich(clean, spans)
                                .font(type_::MONO_CAPTION)
                                .color(k.c.text_muted)
                                .w(560.0)
                                .wrap()
                        }),
                ),
        );
    }
    wrap
}

// Parse ANSI SGR color codes out of terminal output into rich-text spans,
// matching the upstream terminal card which renders ANSI-colored output.
fn ansi_rich(out: &str, base: rune::Color) -> (String, Vec<rune::Span>) {
    fn sgr_color(code: u32, dark: bool) -> rune::Color {
        // standard terminal palette, tuned to the app theme hues
        let hex = match code {
            30 | 40 => "#0d0d0d",
            31 | 41 => "#e5534b",
            32 | 42 => "#00a240",
            33 | 43 => "#b57e08",
            34 | 44 => "#90b8e8",
            35 | 45 => "#9673b9",
            36 | 46 => "#0891b2",
            37 | 47 => if dark { "#d4d4d4" } else { "#555555" },
            90 => "#6e6e6e",
            91 => "#ff6b61",
            92 => "#2ecc71",
            93 => "#e5a50a",
            94 => "#a8ccf0",
            95 => "#b08fd0",
            96 => "#22b8cf",
            _ => "#888888",
        };
        crate::theme::c(hex)
    }
    let mut clean = String::with_capacity(out.len());
    let mut spans: Vec<rune::Span> = Vec::new();
    let mut cur_color: Option<rune::Color> = None;
    let mut seg_start = 0usize;
    let bytes = out.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            // flush current segment
            if clean.len() > seg_start {
                if let Some(c) = cur_color {
                    spans.push(rune::Span::new(seg_start, clean.len()).color(c));
                }
            }
            seg_start = clean.len();
            // scan to end of escape sequence (letter terminator)
            let mut j = i + 2;
            while j < bytes.len() && !(bytes[j] as char).is_ascii_alphabetic() {
                j += 1;
            }
            if j >= bytes.len() {
                break;
            }
            let final_byte = bytes[j];
            let params = &out[i + 2..j];
            if final_byte == b'm' {
                for p in params.split(';') {
                    let code: u32 = p.parse().unwrap_or(0);
                    match code {
                        0 => {
                            cur_color = None;
                        }
                        1 => {}
                        38 | 48 => {}
                        _ => {
                            cur_color = Some(sgr_color(code, true));
                        }
                    }
                }
            }
            i = j + 1;
        } else {
            // copy one char (utf8 safe: find char boundary)
            let ch_len = utf8_len(bytes[i]);
            clean.push_str(&out[i..(i + ch_len).min(out.len())]);
            i += ch_len;
        }
    }
    if clean.len() > seg_start {
        if let Some(c) = cur_color {
            spans.push(rune::Span::new(seg_start, clean.len()).color(c));
        }
    }
    let _ = base;
    (clean, spans)
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 { 1 } else if b >> 5 == 0b110 { 2 } else if b >> 4 == 0b1110 { 3 } else { 4 }
}

fn parse_iso(ts: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| d.timestamp())
        .unwrap_or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%dT%H:%M:%S%.f")
                .map(|d| d.and_utc().timestamp())
                .unwrap_or(0)
        })
}

fn transcript(s: &ShellState, k: &Kit, win_h: f32) -> El {
    // upstream MessagesTimeline: user rows are right-aligned bubbles
    // (w-max max-w-[28rem] squircle rounded-[1rem] px-3.5 py-2.5), assistant rows are
    // full-width markdown with no role label, in the same 736px chat column as the composer.
    let mut list = col().key("transcript-list").gap(28.0).px(16.0).pt(16.0).pb(24.0).w_full();
    let total_msgs = s.messages.len();
    let visible_limit = s.transcript_visible_limit.max(40);
    let start_idx = total_msgs.saturating_sub(visible_limit);
    let mut tool_idx = 0usize;
    if start_idx > 0 {
        if let Some(first_visible_ts) = s.messages[start_idx..]
            .iter()
            .find(|m| !m.created_at.is_empty())
            .map(|m| m.created_at.as_str())
        {
            while tool_idx < s.tools.len() && s.tools[tool_idx].created_at.as_str() < first_visible_ts {
                tool_idx += 1;
            }
        }
        list = list.child(
            row().key("transcript-load-earlier-row")
                .w_full()
                .justify_center()
                .child(
                    el().key("transcript-load-earlier")
                        .role("button")
                        .label(format!("Load earlier messages ({start_idx} hidden)"))
                        .px(12.0)
                        .py(6.0)
                        .radius(999.0)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_base)
                        .hover_fill(k.c.layer_02)
                        .child(
                            text(format!("Load earlier messages ({start_idx} hidden)"))
                                .font(type_::MONO_CAPTION)
                                .color(k.c.text_muted),
                        )
                        .on_press(|s: &mut crate::state::ShellState| {
                            s.transcript_visible_limit = s.transcript_visible_limit.saturating_add(120);
                        }),
                ),
        );
    }
    let mut work_block: Option<El> = None;
    for (i, m) in s.messages.iter().enumerate().skip(start_idx) {
        if m.role == "assistant" {
            // upstream interleaving: inside one turn each intermediate assistant
            // text renders italic muted inside the work block, followed by the
            // tool phase it narrated; the final text renders as full markdown.
            let next_boundary = s.messages[i + 1..]
                .iter()
                .find(|n| n.role == "user" || n.role == "assistant")
                .map(|n| n.created_at.as_str())
                .unwrap_or("\u{10ffff}");
            let next_user = s.messages[i + 1..]
                .iter()
                .find(|n| n.role == "user")
                .map(|n| n.created_at.as_str())
                .unwrap_or("\u{10ffff}");
            let is_intermediate = s.messages[i + 1..]
                .iter()
                .take_while(|n| n.role != "user")
                .any(|n| n.role == "assistant");
            let batch_start = tool_idx;
            while tool_idx < s.tools.len() && s.tools[tool_idx].created_at.as_str() < next_boundary {
                tool_idx += 1;
            }
            let batch: Vec<usize> = (batch_start..tool_idx).collect();
            // the turn is live while working and no further user input has arrived
            let is_live = s.working && !s.messages[i + 1..].iter().any(|n| n.role == "user");
            if (!batch.is_empty() || is_intermediate) && work_block.is_none() {
                // trigger row — duration spans the whole turn's tools
                let start_ts = parse_iso(&m.created_at);
                let end_ts = if is_live {
                    chrono::Utc::now().timestamp()
                } else {
                    s.tools
                        .iter()
                        .filter(|t| t.created_at.as_str() < next_user)
                        .map(|t| parse_iso(&t.created_at))
                        .max()
                        .unwrap_or(start_ts)
                };
                let secs = (end_ts - start_ts).max(0);
                let dur = if secs >= 60 {
                    format!("{}m {}s", secs / 60, secs % 60)
                } else {
                    format!("{}s", secs)
                };
                let tkey = format!("turn-{}", m.created_at);
                let expanded = is_live || s.expanded_turns.contains(&tkey);
                let label = if is_live {
                    format!("Working for {}", dur)
                } else {
                    format!("Worked for {}", dur)
                };
                let chev = if expanded && !is_live { "\u{2304}" } else { "\u{203a}" };
                let label_text = if is_live { label.clone() } else { format!("{} {}", label, chev) };
                let tk = tkey.clone();
                let row_el = row().key(format!("{tkey}-row"))
                    // upstream trigger measures 28.5px tall, text-ui 13px muted 49%
                    .h(28.5)
                    .items_center()
                    .child(text(label_text).font(type_::LABEL).color(k.c.text_muted));
                // the whole work block — trigger plus rows — is one tight container
                // child; upstream packs these rows without the transcript's 28px gap.
                let mut blk = col().key(format!("{tkey}-block")).w_full();
                if is_live {
                    blk = blk.child(el().key(tkey.clone()).child(row_el));
                } else {
                    blk = blk.child(
                        el().key(tkey.clone())
                            .role("button")
                            .label(label.clone())
                            .on_press(move |s: &mut crate::state::ShellState| {
                                if s.expanded_turns.contains(&tk) {
                                    s.expanded_turns.remove(&tk);
                                } else {
                                    s.expanded_turns.insert(tk.clone());
                                }
                            })
                            .child(row_el),
                    );
                }
                work_block = Some(blk);
            }
            if let Some(mut blk) = work_block.take() {
                if is_intermediate && !m.body.trim().is_empty() {
                    // intermediate narration: italic muted, inside the block
                    let mut ifont = type_::BODY;
                    ifont.italic = true;
                    blk = blk.child(
                        el().key(format!("msg-{i}-inter"))
                            .py(2.0)
                            .child(
                                text(m.body.clone())
                                    .font(ifont)
                                    .color(k.c.text_muted)
                                    .wrap()
                                    .max_w(560.0)
                                    .min_w(0.0),
                            ),
                    );
                }
                let tkey2 = format!("turn-{}", m.created_at);
                if !batch.is_empty() && (is_live || s.expanded_turns.contains(&tkey2)) {
                    blk = emit_tool_batch(blk, s, k, &batch);
                }
                work_block = Some(blk);
            }
        }
        if m.role == "user" {
            if let Some(blk) = work_block.take() { list = list.child(blk); }
            let bubble = col()
                .key(format!("msg-{i}-bubble"))
                .w_fit()
                .max_w(448.0)
                .min_w(0.0)
                .fill(user_bubble_fill(s.ui_dark_theme()))
                // upstream: radius scales with chat font — 21.56 single-line,
                // 18.85 multiline (text longer than one line)
                .radius(if m.body.contains('\n') || m.body.chars().count() > 60 { 18.85 } else { 21.56 })
                .px(14.0)
                .py(10.0)
                .child({
                // upstream UserMessageCollapsibleText: collapsed clamp at 12 lines
                // with a Show more/less toggle under the text.
                let expanded = s.user_msg_expanded.as_deref() == Some(m.created_at.as_str());
                let t = text(m.body.clone()).font(type_::BODY).color(k.c.text_base).wrap();
                let t = if !expanded { t.max_lines(12) } else { t };
                t.max_w(420.0).min_w(0.0)
            })
            .child({
                // rough line estimate: chars per line at 7px/char over the 560 cap
                let est_lines = (m.body.chars().count() as f32 * 7.0 / 420.0).ceil() as usize + m.body.matches('\n').count();
                if est_lines > 12 {
                    let expanded = s.user_msg_expanded.as_deref() == Some(m.created_at.as_str());
                    let key = m.created_at.clone();
                    el().key(format!("msg-{i}-clamp-toggle"))
                        .role("button")
                        .label(if expanded { "Show less".to_string() } else { "Show more".to_string() })
                        .on_press(move |s: &mut ShellState| {
                            if s.user_msg_expanded.as_deref() == Some(key.as_str()) {
                                s.user_msg_expanded = None;
                            } else {
                                s.user_msg_expanded = Some(key.clone());
                            }
                        })
                        .child(
                            text(if expanded { "Show less".to_string() } else { "Show more".to_string() })
                                .font(type_::LABEL)
                                .color(k.c.text_faint),
                        )
                        .into()
                } else {
                    el().key(format!("msg-{i}-clamp-none")).h(0.0).into()
                }
            });
            // upstream user footer: right-aligned row under the bubble —
            // timestamp then Copy / Edit / Revert, hover-revealed upstream (always
            // visible here: rune rows cannot yet track group hover).
            let uhhmm = m.created_at.get(11..16).unwrap_or("");
            let uh: u32 = uhhmm.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
            let umm = uhhmm.get(3..5).unwrap_or("00");
            let utime = if uhhmm.is_empty() {
                String::new()
            } else {
                let (h12, ampm) = if uh == 0 { (12, "AM") } else if uh < 12 { (uh, "AM") } else if uh == 12 { (12, "PM") } else { (uh - 12, "PM") };
                format!("{h12}:{umm} {ampm}")
            };
            let ucopy = m.body.clone();
            let ufooter = row().key(format!("msg-{i}-ufooter"))
                .gap(8.0)
                .pt(2.0)
                .items_center()
                .child(text(utime).font(type_::LABEL).color(k.c.text_faint))
                .child(
                    el().key(format!("ucopy-{i}"))
                        .role("button")
                        .label("Copy message")
                        .size(16.0, 16.0)
                        .center()
                        .child(rune::icon(&rune_theme_opencode::icons::COPY, 11.0).color(k.c.text_faint))
                        .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                            tx.copy(ucopy.clone());
                        }),
                )
                .child(
                    el().key(format!("uedit-{i}"))
                        .role("button")
                        .label("Edit message")
                        .size(16.0, 16.0)
                        .center()
                        .child(rune::icon(&crate::central_icons::CI_PENCIL, 11.0).color(k.c.text_faint)),
                )
                .child(
                    el().key(format!("urevert-{i}"))
                        .role("button")
                        .label("Revert to message")
                        .size(16.0, 16.0)
                        .center()
                        .child(rune::icon(&crate::central_icons::CI_UNDO, 11.0).color(k.c.text_faint)),
                );
            let ukey = m.created_at.clone();
            let ukey2 = ukey.clone();
            let ufoot = if s.hover_user_msg.as_deref() == Some(ukey.as_str()) {
                ufooter.into()
            } else {
                el().key(format!("msg-{i}-ufooter-none")).h(0.0).into()
            };
            list = list.child(
                col().key(format!("msg-{i}"))
                    .w_full()
                    .items_end()
                    .on_hover_change(move |s: &mut ShellState, inside: bool, _tx: &mut rune::Tx| {
                        if inside {
                            s.hover_user_msg = Some(ukey2.clone());
                        } else if s.hover_user_msg.as_deref() == Some(ukey2.as_str()) {
                            s.hover_user_msg = None;
                        }
                    })
                    .child(bubble)
                    .child(ufoot),
            );
        } else {
            let time_label = {
                let hhmm = m.created_at.get(11..16).unwrap_or("");
                let h: u32 = hhmm.get(..2).and_then(|x| x.parse().ok()).unwrap_or(0);
                let mm = hhmm.get(3..5).unwrap_or("00");
                if hhmm.is_empty() {
                    String::new()
                } else {
                    let (h12, ampm) = if h == 0 { (12, "AM") } else if h < 12 { (h, "AM") } else if h == 12 { (12, "PM") } else { (h - 12, "PM") };
                    format!("{h12}:{mm} {ampm}")
                }
            };
            let copy_body = m.body.clone();
            let actions = row().key(format!("msg-{i}-actions"))
                .gap(10.0)
                .pt(2.0)
                .items_center()
                .child(
                    el().key(format!("copy-{i}"))
                        .role("button")
                        .label("Copy message")
                        .size(16.0, 16.0)
                        .center()
                        .child(
                            rune::icon(&rune_theme_opencode::icons::COPY, 12.0)
                                .color(k.c.text_muted),
                        )
                        .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                            tx.copy(copy_body.clone());
                        }),
                )
                .child(
                    el().key(format!("fork-{i}"))
                        .role("button")
                        .label("Fork from message")
                        .size(16.0, 16.0)
                        .center()
                        .child(
                            rune::icon(&crate::central_icons::CI_FORK, 12.0)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    el().key(format!("pin-msg-{i}"))
                        .role("button")
                        .label("Pin message")
                        .size(16.0, 16.0)
                        .center()
                        .child(
                            rune::icon(&crate::central_icons::CI_PIN, 12.0)
                                .color(k.c.text_muted),
                        ),
                )
                .child(
                    text(time_label).font(type_::LABEL).color(k.c.text_faint),
                );
            let is_intermediate = m.role == "assistant" && s.messages[i + 1..]
                .iter()
                .take_while(|n| n.role != "user")
                .any(|n| n.role == "assistant");
            if !is_intermediate {
                if let Some(blk) = work_block.take() { list = list.child(blk); }
                list = list.child(
                    col().key(format!("msg-{i}"))
                        .w_full()
                        .gap(2.0)
                        .child(crate::visuals::render_assistant_content(&m.body, &s.visuals, &format!("msg-{i}"), s, k))
                        .child(actions),
                );
            }
        }
    }
    if let Some(blk) = work_block.take() { list = list.child(blk); }
    if tool_idx < s.tools.len() {
        let batch: Vec<usize> = (tool_idx..s.tools.len()).collect();
        let block = col().key("trailing-tools-block").w_full();
        list = list.child(emit_tool_batch(block, s, k, &batch));
    }
    if s.working {
        // upstream: plain shimmering text, text-ui-lg font-medium muted — no icon prefix
        list = list.child(
            row().key("working-row")
                .items_center()
                .child(
                    motion::thinking_shimmer(
                        text("Thinking")
                            .font(type_::SECTION)
                            .color(k.c.text_muted),
                    ),
                ),
        );
    }
    if s.messages.is_empty() && s.selected_thread.is_some() {
        list = list.child(
            text("")
                .font(type_::BODY)
                .color(k.c.text_faint),
        );
    }
    // explicit viewport height: the flex chain does not propagate bounded
    // heights reliably in the real window, so the composer gets pushed out.
    // window minus the 36pt tab strip, the composer wrap (112) and slack.
    col().key("transcript")
        .h((win_h - 160.0).max(120.0))
        .w_full()
        .px(20.0 * crate::type_scale::ui_density_scale(s.appearance_density))
        .items_center()
        .scroll(rune::ScrollSpec::stick_bottom())
        .child(col().key("transcript-column").w_full().max_w(crate::composer::chat_column_max(s.appearance_chat_width)).min_w(0.0).child(list))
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
                text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
            ),
        );
    if !trailing.is_empty() {
        r = r.child(
            text(trailing.to_string()).font(type_::LABEL).color(k.c.text_muted),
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
        .pin(None, Some(44.0), Some(10.0), None)
        .child(env_panel(k))
        .into()
}

fn env_panel(k: &Kit) -> El {
    // upstream right-hand environment panel verbatim from the live capture:
    // Automations tabs first, then Environment (local servers), Usage, Editor.
    let eyebrow = |key: &str, label: &str| -> El {
        row().key(format!("env-eb-{key}"))
            .w_full()
            .px(4.0)
            .py(4.0)
            .items_center()
            .child(
                el().key(format!("env-eb-{key}-l")).grow(1.0).child(
                    text(label.to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint),
                ),
            )
            .child(
                rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_faint),
            )
            .into()
    };
    col().key("env-panel")
        .w(232.0)
        .radius(12.0)
        .border(1.0, k.c.border_base)
        .fill(k.c.bg_base)
        .child(
            col().key("env-body")
                .px(10.0)
                .py(10.0)
                .gap(4.0)
                .child(eyebrow("automations", "Automations"))
                .child(
                    row().key("env-auto-tabs")
                        .w_full()
                        .gap(4.0)
                        .px(2.0)
                        .child(
                            el().key("env-auto-synbot")
                                .px(8.0)
                                .py(4.0)
                                .radius(6.0)
                                .fill(k.c.layer_02)
                                .child(text("Mates events".to_string()).font(type_::LABEL).color(k.c.text_base)),
                        )
                        .child(
                            el().key("env-auto-project")
                                .px(8.0)
                                .py(4.0)
                                .child(text("On project events".to_string()).font(type_::LABEL).color(k.c.text_muted)),
                        ),
                )
                .child(el().key("env-gap-0").h(6.0))
                .child(eyebrow("environment", "Environment"))
                .child(
                    row().key("env-localservers")
                        .w_full()
                        .px(4.0)
                        .py(5.0)
                        .gap(7.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::TERMINAL, 12.0).color(k.c.text_muted))
                        .child(
                            el().key("env-ls-label").grow(1.0).child(
                                text("Local Servers".to_string()).font(type_::LABEL).color(k.c.text_base),
                            ),
                        )
                        .child(
                            el().key("env-ls-dot")
                                .size(6.0, 6.0)
                                .radius(3.0)
                                .fill(crate::theme::c("#22c55e")),
                        )
                        .child(text("1".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_faint)),
                )
                .child(el().key("env-gap-1").h(6.0))
                .child(eyebrow("usage", "Usage"))
                .child(
                    row().key("env-usage-devin")
                        .w_full()
                        .px(4.0)
                        .py(5.0)
                        .gap(7.0)
                        .items_center()
                        .child(rune::icon(&rune_kit::glyphs::SPARKLE, 12.0).color(k.c.text_muted))
                        .child(
                            el().key("env-usage-label").grow(1.0).child(
                                text("Devin".to_string()).font(type_::LABEL).color(k.c.text_base),
                            ),
                        )
                        .child(
                            col().key("env-usage-nums")
                                .gap(1.0)
                                .child(text("Daily  67%".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted))
                                .child(text("Weekly  83%".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                        ),
                )
                .child(el().key("env-gap-2").h(6.0))
                .child(eyebrow("editor", "Editor"))
                .child(env_row(&rune_theme_opencode::icons::PROMPT, "Editor view", "", k))
                .child(env_row(&rune_kit::glyphs::ARROW_RIGHT, "Open in Antigravity", "", k)),
        )
        .into()
}




fn toast_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream ui/toast.tsx non-compact: items-start, icon top-left, title
    // font-normal, description 72%, inline ghost action buttons, close top-right.
    if s.toasts.is_empty() {
        return el().key("toasts-empty").h(0.0);
    }
    let mut stack = col().key("toast-stack").gap(8.0).items_center();
    for t in s.toasts.iter().take(3) {
        let id = t.id;
        let provider_actions = t.provider_actions;
        let action_label = t.action_label.clone();
        let action_thread_id = t.action_thread_id.clone();
        let action_path = t.action_path.clone();
        let mut text_col = col().key(format!("toast-text-{id}"))
            .grow(1.0)
            .gap(2.0)
            .child(text(t.title.clone()).font(type_::LABEL).color(k.c.text_base))
            .child(text(t.body.clone()).font(type_::LABEL).color(k.c.text_muted).wrap());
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
                            .child(text("Review updates".to_string()).font(type_::LABEL).color(k.c.text_base))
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
                            .child(text("Update all".to_string()).font(type_::LABEL).color(k.c.text_base))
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
        if !action_label.is_empty() && (!action_thread_id.is_empty() || !action_path.is_empty()) {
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
                            .px(6.0)
                            .py(2.0)
                            .radius(6.0)
                            .child(text(action_label).font(type_::LABEL).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                if !action_tid.is_empty() {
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
                                }
                                s.toasts.retain(|x| x.id != id);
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
                            .size(20.0, 20.0)
                            .center()
                            .child(
                                rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0)
                                    .color(k.c.text_muted),
                            )
                            .on_press(move |s: &mut ShellState| {
                                s.toasts.retain(|x| x.id != id);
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


pub fn inbox_threads_card(s: &crate::state::ShellState, k: &Kit) -> El {
    // upstream InboxTaskList groups: Needs you / In progress / Ready for review / Failed
    // upstream sort inside needsYou: approval → input → plan, then the rest.
    let mut needs: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| t.needs_you).collect();
    needs.sort_by_key(|t| match t.needs_reason.as_str() {
        "approve a command" => 0,
        "has a question" => 1,
        "plan ready" => 2,
        _ => 3,
    });
    let working: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| !t.needs_you && matches!(t.turn_status.as_str(), "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending")).collect();
    let failed: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| !t.needs_you && matches!(t.turn_status.as_str(), "error" | "failed")).collect();
    let finished: Vec<&crate::state::ThreadRow> = s.threads.iter().filter(|t| !t.needs_you && !t.turn_status.is_empty() && !matches!(t.turn_status.as_str(), "running" | "in-progress" | "in_progress" | "streaming" | "queued" | "pending" | "error" | "failed")).collect();
    let total = needs.len() + working.len() + finished.len() + failed.len() + s.review_items.len();
    if total == 0 {
        return el().key("inbox-threads-empty").h(0.0).into();
    }
    let mut card = col().key("inbox-threads-card")
        .w(300.0)
        .px(14.0)
        .py(10.0)
        .gap(8.0)
        .radius(10.0)
        .fill(k.c.layer_01);
    let group = |card: El, label: &str, rows: Vec<&crate::state::ThreadRow>, key: &str, k: &Kit| -> El {
        if rows.is_empty() { return card; }
        let mut g = col().key(format!("inbox-group-{key}")).w_full().gap(2.0);
        g = g.child(
            row().key(format!("inbox-group-{key}-head"))
                .items_center()
                .gap(6.0)
                .py(3.0)
                .child(text(label.to_string()).font(rune::TextStyle::new(12.0, 500.0)).color(k.c.text_muted))
                .child(text(format!("{}", rows.len())).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_faint)),
        );
        for t in rows.iter().take(5) {
            let tid = t.id.clone();
            // upstream row: state glyph per group + title (+ reason suffix for needs/failed)
            let (icon, icon_color) = match key {
                "needs" => (&crate::central_icons::CI_CIRCLE_INFO, crate::theme::c("#3b82f6")),
                "working" => (&crate::central_icons::CI_LOADER, k.c.text_muted),
                "finished" => (&crate::central_icons::CI_CHECK_CIRCLE, crate::theme::c("#22c55e")),
                "failed" => (&crate::central_icons::CI_CIRCLE_X, crate::theme::c("#ef4444")),
                _ => (&crate::central_icons::CI_CIRCLE_INFO, k.c.text_muted),
            };
            let reason = if key == "failed" {
                "turn failed".to_string()
            } else if key == "needs" {
                t.needs_reason.clone()
            } else {
                String::new()
            };
            let title = truncate_chars(&t.title, 30);
            let icon_el: El = if key == "working" {
                motion::spin_stepped(
                    el().key(format!("inbox-spin-{}", t.id))
                        .size(13.0, 13.0)
                        .center()
                        .child(rune::icon(icon, 13.0).color(icon_color)),
                )
            } else {
                rune::icon(icon, 13.0).color(icon_color).into()
            };
            g = g.child(
                motion::interactive_row(
                    row().key(format!("inbox-thread-{key}-{}", t.id))
                        .role("button")
                        .w_full()
                        .px(4.0)
                        .py(3.0)
                        .radius(6.0)
                        .items_center()
                        .gap(8.0)
                        .child(icon_el)
                        .child(
                            col().key(format!("inbox-thread-{key}-{}-copy", t.id))
                                .grow(1.0)
                                .gap(1.0)
                                .child(text(title).font(type_::LABEL).color(k.c.text_base))
                                .child({
                                    let project = s.projects.iter().find(|p| p.id == t.project_id).map(|p| p.name.clone()).unwrap_or_default();
                                    let meta = if reason.is_empty() {
                                        project.clone()
                                    } else if project.is_empty() {
                                        reason.clone()
                                    } else {
                                        format!("{} · {}", project, reason)
                                    };
                                    text(truncate_chars(&meta, 34)).font(rune::TextStyle::new(10.0, 400.0)).color(k.c.text_faint)
                                }),
                        )
                        .child(text(t.time_display.clone()).font(rune::TextStyle::new(10.0, 400.0)).color(k.c.text_faint)),
                    k.c.layer_02,
                )
                .on_press(move |_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::OpenThread(tid.clone()));
                }),
            );
        }
        // append group into the card column
        let mut card_col = card;
        card_col = card_col.child(g);
        card_col
    };
    if needs.is_empty() && !s.review_items.is_empty() {
        // upstream: the Needs-you heading count includes PR review items
        card = card.child(
            row().key("inbox-group-needs-head")
                .items_center()
                .gap(6.0)
                .py(3.0)
                .child(text("Needs you".to_string()).font(rune::TextStyle::new(12.0, 500.0)).color(k.c.text_muted))
                .child(text(format!("{}", s.review_items.len())).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_faint)),
        );
    } else {
        card = group(card, "Needs you", needs.clone(), "needs", k).into();
    }
    // PR review row inside needs-you group per upstream
    if !s.review_items.is_empty() {
        let n = s.review_items.len();
        card = card.child(
            row().key("inbox-pr-review-row")
                .role("button")
                .w_full()
                .items_center()
                .gap(8.0)
                .py(3.0)
                .on_press(|s: &mut ShellState| {
                    s.surface = "codereview".into();
                    crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                })
                .child(text(truncate_chars(&format!("{} {} to review", n, if n == 1 { "pull request" } else { "pull requests" }), 34)).font(type_::LABEL).color(k.c.text_base)),
        );
    }
    card = group(card, "In progress", working, "working", k).into();
    card = group(card, "Ready for review", finished, "finished", k).into();
    card = group(card, "Failed", failed, "failed", k).into();
    card.into()
}

pub fn inbox_summary_line(s: &crate::state::ShellState) -> String {
    // upstream: "{date}. N thing(s) need you.{tasks}" composite — needsYou threads
    // (approval/input/plan) + review requests + automation triage unread runs.
    let base = inbox_greeting();
    let threads_n = s.threads.iter().filter(|t| t.needs_you).count();
    let reviews_n = s.review_items.len();
    let automation_n: usize = s.automations.iter()
        .map(|a| a.runs.iter().filter(|r| r.unread).count())
        .sum();
    let needs = threads_n + reviews_n + automation_n;
    let open_tasks = s.todos.iter().filter(|(_, _, d)| !d).count();
    let task_summary = if open_tasks > 0 {
        format!(" {} {} to do.", open_tasks, if open_tasks == 1 { "task" } else { "tasks" })
    } else { String::new() };
    if needs > 0 {
        format!("{}. {} {} you.{}", base, needs, if needs == 1 { "thing needs" } else { "things need" }, task_summary)
    } else if open_tasks > 0 {
        format!("{}.{}", base, task_summary)
    } else {
        format!("{}. You're all caught up.", base)
    }
}

pub fn inbox_greeting() -> String {
    // upstream: "Good morning/afternoon/evening, weekday, month day."
    let now = chrono::Local::now();
    let hour = now.format("%H").to_string().parse::<u32>().unwrap_or(12);
    let part = if hour < 12 { "Good morning" } else if hour < 18 { "Good afternoon" } else { "Good evening" };
    format!("{}. {}", part, now.format("%A, %B %-d"))
}

fn inbox_surface(s: &ShellState, k: &Kit) -> El {
    // upstream inbox: greeting header, task tabs, add-task row, sign-in banner
    let _ = s;
    // upstream: the digest card renders only when buildInboxDigest yields sentences —
    // anything to say about today or yesterday. with no usage at all the section is a
    // single plain tile line, and the tiles grid disappears with it.
    let has_digest = s.recap_today_prompts > 0 || s.recap_yesterday_prompts > 0;
    col().key("inbox")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .px(42.0)
        .pt(41.0)
        .pb(50.0)
        .gap(6.0)
        .child(
            row().key("inbox-header")
                .gap(10.0)
                .items_end()
                .child(text("Inbox").font(rune::TextStyle::new(30.0, 500.0).lh(36.0).tracking(-0.75)).color(k.c.text_base))
                .child(
                    text(truncate_chars(&inbox_summary_line(s), 110))
                        .font(rune::TextStyle::new(14.0, 400.0).lh(21.0))
                        .color(k.c.text_muted),
                ),
        )
        .child(el().key("inbox-gap").h(14.0))
        .child(
            row().key("inbox-grid")
                .w_full()
                .gap(18.0)
                .items_start()
                .child(
                    col().key("inbox-left-col")
                        .w(396.0)
                        .gap(12.0)
                        .child(inbox_threads_card(s, k))
                        .child(
                    col().key("inbox-card")
                        .px(14.0)
                        .py(12.0)
                        .gap(4.0)
                        .radius(16.0)
                        .fill(if s.ui_dark_theme() { crate::theme::c("#131313") } else { crate::theme::c("#f6f6f6") })
                        .border(1.0, if s.ui_dark_theme() { crate::theme::c("#ffffff08") } else { k.c.border_base })
                        .child(
                            row().key("inbox-tabs")
                                .w_full()
                                .h(28.0)
                                .items_center()
                                .child(
                                    row().key("inbox-tab-today")
                                        .gap(6.0)
                                        .child(text("Today's tasks").font(rune::TextStyle::new(12.0, 400.0).lh(18.0)).color(k.c.text_muted))
                                        .child(text(format!("{}", s.todos.iter().filter(|(_, _, d)| !d).count())).font(rune::TextStyle::new(12.0, 400.0).lh(18.0)).color(k.c.text_muted)),
                                )
                                .child(el().key("inbox-tabs-spacer").grow(1.0))
                                .child(text("All tasks").font(rune::TextStyle::new(12.0, 400.0).lh(18.0)).color(k.c.text_muted)),
                        )
                        .child(
                            row().key("inbox-add")
                                .w_full()
                                .h(42.0)
                                .gap(12.0)
                                .items_center()
                                .child(
                                    el().key("inbox-add-circle")
                                        .size(18.0, 18.0)
                                        .radius(9.0)
                                        .border(1.5, k.c.text_faint),
                                )
                                .child(
                                    el().key("inbox-add-text").shrink().grow(1.0).child(
                                        rune::text_input(&s.inbox_input, rune::TextStyle::new(13.0, 400.0))
                                            .single_line()
                                            .key("inbox-task-input")
                                            .grow(1.0)
                                            .placeholder("Add a task for today, or press Tab to hand it to an agent", k.c.text_faint)
                                            .on_edit(|s: &mut ShellState| &mut s.inbox_input)
                                            .on_submit(|s: &mut ShellState, _tx| {
                                                let t = s.inbox_input.text.clone();
                                                if !t.trim().is_empty() {
                                                    s.inbox_input = rune::TextEdit::new("");
                                                    crate::commands::send(crate::commands::ShellCommand::CreateTodo(t));
                                                }
                                            })
                                            .into(),
                                    ),
                                ),
                        ),
                )
                )
                .child(
                    col().key("inbox-right-col")
                        .grow(1.0)
                        .gap(12.0)
                        .child(if !has_digest {
                            // upstream empty digest: bare tile, one muted line, nothing else
                            col().key("inbox-recap-empty")
                                .w_full()
                                .px(20.0)
                                .py(18.0)
                                .radius(16.0)
                                .fill(if s.ui_dark_theme() { crate::theme::c("#131313") } else { k.c.layer_02 })
                                .border(1.0, if s.ui_dark_theme() { crate::theme::c("#ffffff08") } else { k.c.border_base })
                                .child(
                                    text("Nothing ran yet today. This fills in as your agents work.".to_string())
                                        .font(rune::TextStyle::new(14.0, 400.0))
                                        .color(k.c.text_muted),
                                )
                                .into()
                        } else {
                            col().key("inbox-recap-card")
                                .w_full()
                                .px(28.0)
                                .py(24.0)
                                .gap(20.0)
                                .radius(16.0)
                                .fill(k.c.layer_02)
                                .child(
                                    // upstream DigestCard: header row INSIDE the tile,
                                    // small muted, "Updated HH:MM" tabular on the right.
                                    row().key("inbox-day-section-header")
                                        .w_full()
                                        .items_center()
                                        .child(text("Your day so far".to_string()).font(type_::LABEL).color(k.c.text_muted))
                                        .child(el().key("inbox-day-sec-spacer").grow(1.0))
                                        .child(text(format!("Updated {}", chrono::Local::now().format("%I:%M %p"))).font(type_::LABEL).color(k.c.text_faint)),
                                )
                                .child(
                                    el().key("inbox-recap-text").child({
                                        // upstream digest copy: composed sentences — prompts across chats with a
                                        // yesterday delta, where the work went, agent time with failures.
                                        let bold = type_::BODY;
                                        let fmt_tokens = |n: i64| -> String {
                                            if n >= 1000 {
                                                let v = n as f64 / 1000.0;
                                                let r = (v * 10.0).round() / 10.0;
                                                if r == r.trunc() { format!("{}k", r as i64) } else { format!("{r:.1}k") }
                                            } else { format!("{n}") }
                                        };
                                        let plural = |n: i64, one: &str, many: &str| -> String {
                                            if n == 1 { format!("{n} {one}") } else { format!("{n} {many}") }
                                        };
                                        let mut sentence;
                                        if s.recap_today_prompts == 0 && s.recap_today_tokens == 0 {
                                            if s.recap_yesterday_prompts > 0 {
                                                let model_bit = {
                                                    let m = if s.recap_top_model.is_empty() { "Adaptive" } else { s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model) };
                                                    format!(", mostly with **{m}**.")
                                                };
                                                sentence = format!(
                                                    "Nothing ran yet today. Yesterday you sent **{}** and used **{} tokens**{}",
                                                    plural(s.recap_yesterday_prompts, "prompt", "prompts"),
                                                    fmt_tokens(s.recap_yesterday_tokens),
                                                    model_bit,
                                                );
                                            } else {
                                                sentence = "Nothing ran yet today.".to_string();
                                            }
                                        } else {
                                            let delta = if s.recap_yesterday_prompts > 0 && s.recap_today_prompts != s.recap_yesterday_prompts {
                                                let pct = (s.recap_today_prompts - s.recap_yesterday_prompts).abs() * 100 / s.recap_yesterday_prompts.max(1);
                                                if s.recap_today_prompts > s.recap_yesterday_prompts {
                                                    format!(", {pct}% more than this time yesterday")
                                                } else {
                                                    format!(", {pct}% fewer than this time yesterday")
                                                }
                                            } else {
                                                String::new()
                                            };
                                            sentence = format!(
                                                "You sent **{}** across **{}{}**.",
                                                plural(s.recap_today_prompts, "prompt", "prompts"),
                                                plural(s.recap_chats.max(1), "chat", "chats"),
                                                delta,
                                            );
                                            if !s.recap_proj_title.is_empty() && !s.recap_top_model.is_empty() {
                                                sentence.push_str(&format!(
                                                    " Most of it went into **{}**, with ✿ **{}** doing the work.",
                                                    s.recap_proj_title,
                                                    s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model),
                                                ));
                                            }
                                            if s.recap_agent_ms > 0 {
                                                let secs = s.recap_agent_ms / 1000;
                                                let mins = secs / 60;
                                                let dur = if mins >= 60 {
                                                    format!("{}h {}m", mins / 60, mins % 60)
                                                } else if mins >= 1 {
                                                    format!("{mins}m")
                                                } else {
                                                    format!("{secs}s")
                                                };
                                                let failed_bit = if s.recap_failed_turns == 0 { ".".to_string() } else { format!(", and **{}** failed.", plural(s.recap_failed_turns, "turn", "turns")) };
                                                sentence.push_str(&format!(" Your agents ran for **{dur}**{failed_bit}"));
                                            }
                                        }
                                        let _ = bold;
                                        let _ = fmt_tokens;
                                        // upstream copy: text-ui-xl (~20px) leading-relaxed, muted,
                                        // facts bold in the foreground color. rendered as one
                                        // wrapping text with bold spans over the **-marked ranges.
                                        let mut plain = String::new();
                                        let mut spans: Vec<rune::Span> = Vec::new();
                                        let mut rest = sentence.as_str();
                                        let mut bold_on = false;
                                        loop {
                                            match rest.find("**") {
                                                Some(i) => {
                                                    let chunk = &rest[..i];
                                                    let start = plain.len();
                                                    plain.push_str(chunk);
                                                    if bold_on && !chunk.is_empty() {
                                                        spans.push(rune::Span::new(start, plain.len()).bold().color(k.c.text_base));
                                                    }
                                                    bold_on = !bold_on;
                                                    rest = &rest[i + 2..];
                                                }
                                                None => {
                                                    let start = plain.len();
                                                    plain.push_str(rest);
                                                    if bold_on && !rest.is_empty() {
                                                        spans.push(rune::Span::new(start, plain.len()).bold().color(k.c.text_base));
                                                    }
                                                    break;
                                                }
                                            }
                                        }
                                        el().key("inbox-recap-md").w_full().child(
                                            text(plain)
                                                .font(rune::TextStyle { size: 20.0, weight: 400.0, line_height: 32.0, ..rune::TextStyle::new(20.0, 400.0) })
                                                .color(k.c.text_muted)
                                                .spans(spans)
                                                .w(650.0)
                                                .wrap(),
                                        ).into()
                                    }),
                                )
                                .child(el().key("inbox-recap-divider").w_full().h(1.0).fill(k.c.border_base))
                                .child(crate::inbox_slots::slot_columns(s, k))
                                .into()
                        })
                        .child(
                            if !has_digest {
                                row().key("inbox-tiles-no-digest")
                                    .w_full()
                                    .gap(12.0)
                                    .child(inbox_tile(
                                        "inbox-tile-devin",
                                        s.quota_title.clone(),
                                        s.quota_value.clone(),
                                        s.quota_detail.clone(),
                                        k,
                                    ))
                                    .into()
                            } else if s.recap_today_prompts == 0 {
                                // upstream empty-day: "Yesterday you used" + "Left on Devin, weekly" tiles only
                                let yt = if s.recap_yesterday_tokens >= 1000 {
                                    let v = s.recap_yesterday_tokens as f64 / 1000.0;
                                    let r = (v * 10.0).round() / 10.0;
                                    if r == r.trunc() { format!("{}k tokens", r as i64) } else { format!("{r:.1}k tokens") }
                                } else { format!("{} tokens", s.recap_yesterday_tokens) };
                                let detail = if s.recap_yesterday_prompts == 0 { "No prompts".to_string() } else { format!("{} prompts, mostly {}", s.recap_yesterday_prompts, if s.recap_top_model.is_empty() { "Adaptive".to_string() } else { s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model).to_string() }) };
                                col().key("inbox-tile-grid")
                                    .w_full()
                                    .gap(12.0)
                                    .child(
                                        row().key("inbox-tiles-empty")
                                            .w_full()
                                            .gap(12.0)
                                            .child(inbox_tile("inbox-tile-yesterday", "Yesterday you used".to_string(), yt, detail, k))
                                            .child(inbox_tile(
                                                "inbox-tile-devin",
                                                s.quota_title.clone(),
                                                s.quota_value.clone(),
                                                s.quota_detail.clone(),
                                                k,
                                            )),
                                    )
                                    .into()
                            } else {
                                                            col().key("inbox-tile-grid")
                                .w_full()
                                .gap(12.0)
                                .child({
                                    let model_name = if s.recap_top_model.is_empty() { "—".to_string() } else { s.recap_top_model.rsplit('/').next().unwrap_or(&s.recap_top_model).to_string() };
                                    let pct = if s.recap_total_tokens > 0 { s.recap_model_tokens * 100 / s.recap_total_tokens } else { 0 };
                                    let turns_label = if s.recap_model_turns == 1 { "turn" } else { "turns" };
                                    let model_detail = if s.recap_model_turns == 0 { "No turns yet".to_string() } else { format!("{pct}% of tokens, {} {turns_label}", s.recap_model_turns) };
                                    row().key("inbox-tiles-row1")
                                        .w_full()
                                        .gap(12.0)
                                        .child(inbox_tile("inbox-tile-model", "Your best model was".to_string(), model_name, model_detail, k))
                                        .child({
                                            let fmt_tok = |n: i64| -> String { if n >= 1000 { let v = n as f64 / 1000.0; let r = (v * 10.0).round() / 10.0; if r == r.trunc() { format!("{}k", r as i64) } else { format!("{r:.1}k") } } else { format!("{n}") } };
                                            let pp = if s.recap_proj_prompts == 1 { "prompt" } else { "prompts" };
                                            let detail = if s.recap_proj_prompts == 0 { "No prompts yet".to_string() } else { format!("{} {pp}, {} tokens", s.recap_proj_prompts, fmt_tok(s.recap_proj_tokens)) };
                                            let title = if s.recap_proj_title.is_empty() { "—".to_string() } else { s.recap_proj_title.clone() };
                                            inbox_tile("inbox-tile-project", "You worked most on".to_string(), title, detail, k)
                                        })
                                        .child({
                                            let fmt_tok = |n: i64| -> String { if n >= 1000 { let v = n as f64 / 1000.0; let r = (v * 10.0).round() / 10.0; if r == r.trunc() { format!("{}k", r as i64) } else { format!("{r:.1}k") } } else { format!("{n}") } };
                                            let cache_detail = if s.recap_cache_tokens > 0 { format!("{} from cache", fmt_tok(s.recap_cache_tokens)) } else { "Cache reads included".to_string() };
                                            let tok_total = fmt_tok(s.recap_total_tokens);
                                            inbox_tile("inbox-tile-tokens", "You used".to_string(), format!("{tok_total} tokens"), cache_detail, k)
                                        })
                                })
                                .child({
                                    let secs = s.recap_agent_ms / 1000;
                                    let mins = secs / 60;
                                    let dur = if mins >= 60 { format!("{}h {}m", mins / 60, mins % 60) } else if mins >= 1 { format!("{mins}m") } else { format!("{secs}s") };
                                    // upstream detail: "Mostly {morning|afternoon|evening}{, N failed}" / "Nothing failed"
                                    let dominant_slot = {
                                        // hour buckets start at 4am: morning = idx 0..8 (4am-noon),
                                        // afternoon = idx 8..14, evening = idx 14..end
                                        let sum = |r: std::ops::Range<usize>| -> i64 {
                                            s.recap_hour_tokens.iter().enumerate().filter(|(i, _)| r.contains(i)).map(|(_, v)| *v).sum()
                                        };
                                        let m = sum(0..8);
                                        let a = sum(8..14);
                                        let e = sum(14..24);
                                        if m >= a && m >= e { "morning" } else if a >= e { "afternoon" } else { "evening" }
                                    };
                                    let agent_detail = if s.recap_failed_turns == 0 {
                                        "Nothing failed".to_string()
                                    } else {
                                        format!("Mostly {dominant_slot}, {} failed", s.recap_failed_turns)
                                    };
                                    row().key("inbox-tiles-row2")
                                        .w_full()
                                        .gap(12.0)
                                        .child(inbox_tile("inbox-tile-agents", "Your agents worked for".to_string(), dur, agent_detail, k))
                                        .child({
                                            let _ = dominant_slot;
                                            inbox_tile(
                                                "inbox-tile-devin",
                                                s.quota_title.clone(),
                                                s.quota_value.clone(),
                                                s.quota_detail.clone(),
                                                k,
                                            )
                                        })
                                }).into()
                            }
                        )
                                        ),
        )
        .child(el().key("inbox-gap-4").h(24.0))
        .child(
            row().key("inbox-signin")
                .w_full()
                .items_center()
                .child(
                    el().key("inbox-signin-text").grow(1.0).child(
                        text("Sign in to automatically save private recaps across your devices.")
                            .font(type_::LABEL)
                            .color(k.c.text_muted),
                    ),
                )
                .child(
                    row().key("inbox-signin-btn")
                        .role("button")
                        .label("Sign in")
                        .px(10.0)
                        .py(4.0)
                        .radius(6.0)
                        .border(1.0, k.c.border_base)
                        .child(text("Sign in").font(type_::LABEL).color(k.c.text_base))
                        .on_press(|_s: &mut ShellState| {
                            crate::commands::send(crate::commands::ShellCommand::SignInSso("google".to_string()));
                        }),
                ),
        )
        .into()
}

// upstream recap tile anatomy: quiet truncated lead, value row (18px glyph +
// text-ui-xl medium tabular value), tone-colored truncated detail row.
fn inbox_tile(key: &str, lead: String, value: String, detail: String, k: &Kit) -> El {
    // upstream CompactTile: rounded-2xl bg-muted, min-h 104px, justify-between,
    // value text-ui-xl (~20px) font-medium tabular, glyph 18px, detail sm muted.
    col().key(key.to_string())
        .grow(1.0)
        .w_full()
        .h(115.0)
        .px(16.0)
        .py(14.0)
        .justify_between()
        .radius(16.0)
        .fill(k.c.layer_02)
        .child(text(lead).font(type_::LABEL).color(k.c.text_muted).truncate())
        .child(
            row().key(format!("{key}-value")).gap(8.0).items_center()
                .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 18.0).color(k.c.text_base))
                .child(text(value).font(rune::TextStyle::new(20.0, 500.0)).color(k.c.text_base)),
        )
        .child(
            row().key(format!("{key}-detail-row")).gap(8.0).items_center()
                .child(
                    if key.contains("devin") {
                        // upstream UsageProgressTrack: h-1 w-14 rounded track with the
                        // orange used-portion fill (quota tiles only).
                        el().key(format!("{key}-track"))
                            .size(56.0, 4.0)
                            .radius(2.0)
                            .fill(k.c.border_base)
                            .child(
                                el().key(format!("{key}-track-fill"))
                                    .size(12.0, 4.0)
                                    .radius(2.0)
                                    .fill(rune::color::hex("#f97316").unwrap_or(rune::Color::TRANSPARENT)),
                            )
                            .into()
                    } else {
                        el().key(format!("{key}-no-track")).size(0.0, 0.0).into()
                    },
                )
                .child(text(detail).font(type_::LABEL).color(k.c.text_muted).truncate()),
        )
}

fn tasks_kanban_surface(s: &ShellState, k: &Kit) -> El {
    // upstream kanban board: columns In progress / Awaiting you / Draft / Done.
    // simple non-delegated todos land in Draft (open) or Done (completed);
    // delegation-driven columns stay empty until tasks are handed to agents.
    let draft: Vec<&(String, String, bool)> = s.todos.iter().filter(|(_, _, d)| !d).collect();
    let done: Vec<&(String, String, bool)> = s.todos.iter().filter(|(_, _, d)| *d).collect();
    let mut board = row().key("kanban-board").grow(1.0).w_full().px(16.0).py(16.0).gap(12.0).items_start();
    let columns: [(&str, Vec<&(String, String, bool)>); 4] = [
        ("In progress", Vec::new()),
        ("Awaiting you", Vec::new()),
        ("Draft", draft),
        ("Done", done),
    ];
    for (i, (name, cards)) in columns.iter().enumerate() {
        let mut c = col().key(format!("kanban-col-{i}"))
            .grow(1.0)
            .h_full()
            .px(8.0)
            .py(8.0)
            .gap(8.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .child(
                row().key(format!("kanban-col-{i}-header"))
                    .gap(6.0)
                    .items_center()
                    .child(text(name.to_string()).font(type_::TITLE).color(k.c.text_base))
                    .child(text(format!("{}", cards.len())).font(type_::LABEL).color(k.c.text_muted)),
            );
        if cards.is_empty() {
            c = c.child(text("No tasks".to_string()).font(type_::LABEL).color(k.c.text_muted));
        } else {
            for (id, title, _) in cards.iter() {
                c = c.child(
                    col().key(format!("kanban-card-{}", &id[..8.min(id.len())]))
                        .w_full()
                        .px(10.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(k.c.bg_base)
                        .border(1.0, k.c.border_base)
                        .child(text(title.clone()).font(type_::LABEL).color(k.c.text_base)),
                );
            }
        }
        board = board.child(c);
    }
    col().key("tasks")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(board)
        .into()
}

fn task_circle_glyph(done: bool, k: &Kit) -> El {
    // upstream size-4.5 (18px); todo = outline circle, done = filled foreground circle
    let mut e = el()
        .size(18.0, 18.0)
        .radius(9.0)
        .border(1.5, if done { k.c.text_base } else { k.c.text_muted });
    if done {
        e = e.fill(k.c.text_base).child(
            col().key("task-check").grow(1.0).items_center().justify_center().child(
                text("\u{2713}").font(rune::TextStyle::new(10.0, 700.0)).color(k.c.bg_base),
            ),
        );
    }
    e.into()
}

fn todo_rows(s: &ShellState, k: &Kit) -> El {
    // upstream: rows gap-0.5, min-h-10.5 rounded-xl px-3, then quick-add with dashed circle below
    let mut list = col().key("task-rows").gap(2.0);
    let open: Vec<&(String, String, bool)> = s.todos.iter().filter(|(_, _, d)| !d).collect();
    let done: Vec<&(String, String, bool)> = s.todos.iter().filter(|(_, _, d)| *d).collect();
    for (id, title, d) in open.iter() {
        let idc = id.to_string();
        let dc = *d;
        list = list.child(
            row().key(format!("todo-{}", &id[..8.min(id.len())]))
                .role("button")
                .label(format!("Complete {}", title))
                .min_h(42.0)
                .radius(12.0)
                .px(12.0)
                .gap(12.0)
                .items_center()
                .on_press(move |_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::ToggleTodo(idc.clone(), dc));
                })
                .child(task_circle_glyph(*d, k))
                .child(
                    text(title.clone())
                        .font(type_::LABEL)
                        .color(k.c.text_base),
                ),
        );
    }
    // quick add row sits below the list upstream, with a dashed circle
    list = list.child(
        row().key("tasks-add")
            .min_h(42.0)
            .radius(12.0)
            .px(12.0)
            .gap(12.0)
            .items_center()
            .child(
                el().key("tasks-add-circle")
                    .size(18.0, 18.0)
                    .radius(9.0)
                    .border(1.5, k.c.border_base),
            )
            .child(
                rune::text_input(&s.task_input, type_::LABEL)
                    .key("task-input")
                    .grow(1.0)
                    .placeholder("Add a task, or press Tab to hand it to an agent", k.c.text_faint)
                    .on_edit(|s: &mut ShellState| &mut s.task_input)
                    .on_submit(|s: &mut ShellState, _tx| {
                        let t = s.task_input.text.clone();
                        if !t.trim().is_empty() {
                            s.task_input = rune::TextEdit::new("");
                            crate::commands::send(crate::commands::ShellCommand::CreateTodo(t));
                        }
                    })
                    .into(),
            ),
    );
    let mut outer = col().key("task-lists").gap(2.0).child(list);
    if !done.is_empty() {
        let mut donecol = col().key("task-done-rows").gap(2.0);
        for (id, title, d) in done.iter() {
            let idc = id.to_string();
            let dc = *d;
            donecol = donecol.child(
                row().key(format!("todo-done-{}", &id[..8.min(id.len())]))
                    .role("button")
                    .label(format!("Reopen {}", title))
                    .min_h(42.0)
                    .radius(12.0)
                    .px(12.0)
                    .gap(12.0)
                    .items_center()
                    .on_press(move |_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::ToggleTodo(idc.clone(), dc));
                    })
                    .child(task_circle_glyph(true, k))
                    .child(
                        text(title.clone())
                            .font(type_::LABEL)
                            .color(k.c.text_muted),
                    ),
            );
        }
        outer = outer.child(donecol);
    }
    outer.into()
}

fn tasks_surface(s: &ShellState, k: &Kit) -> El {
    // upstream tasks: centered max-w-[36rem] column, title 2xl + dynamic summary caption,
    // open rows then quick-add below, completed section at the bottom; list/kanban toggle in chrome
    if s.tasks_view == "kanban" {
        return tasks_kanban_surface(s, k);
    }
    let open_count = s.todos.iter().filter(|(_, _, d)| !d).count();
    let caption = if s.todos.is_empty() {
        "Add anything you need to do".to_string()
    } else if open_count == 0 {
        "All done".to_string()
    } else {
        format!("{} to do", open_count)
    };
    col().key("tasks")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col().key("tasks-column")
                .grow(1.0)
                .w_full()
                .items_center()
                .child(
                    col().key("tasks-inner")
                        .w_full()
                        .max_w(576.0)
                        .px(24.0)
                        .pt(40.0)
                        .gap(28.0)
                        .child(
                            col().key("tasks-header")
                                .px(12.0)
                                .gap(4.0)
                                .child(text("Tasks").font(rune::TextStyle::new(24.0, 600.0).lh(32.0).tracking(-0.6)).color(k.c.text_base))
                                .child(
                                    text(caption)
                                        .font(type_::LABEL)
                                        .color(k.c.text_muted),
                                ),
                        )
                        .child(todo_rows(s, k)),
                ),
        )
        .into()
}

fn review_row_glyph(r: &crate::state::ReviewRow) -> (&'static rune::Icon, rune::Color) {
    // upstream GitHubItemStateGlyph: open PR green, merged purple, closed red; issues similar
    if r.kind == "issue" {
        let color = if r.state == "CLOSED" || r.state == "closed" { crate::theme::c("#a371f7") } else { crate::theme::c("#3fb950") };
        return (&crate::central_icons::CI_CIRCLE_INFO, color);
    }
    let color = if r.is_draft {
        crate::theme::c("#6e7681")
    } else if r.state == "MERGED" || r.state == "merged" {
        crate::theme::c("#a371f7")
    } else if r.state == "CLOSED" || r.state == "closed" {
        crate::theme::c("#f85149")
    } else {
        crate::theme::c("#3fb950")
    };
    (&crate::central_icons::CI_BRANCH_SIMPLE, color)
}

fn codereview_surface(s: &ShellState, k: &Kit) -> El {
    // upstream code review: left sub-sidebar (search, all/prs/issues tabs, list)
    // + main pane asking to select a PR or issue.
    row().key("codereview")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col().key("cr-sidebar")
                .w(304.0)
                .h_full()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .px(14.0)
                .pt(18.0)
                .pb(10.0)
                .gap(10.0)
                .child(
                    row().key("cr-header")
                        .items_center()
                        .child(
                            el().key("cr-title").grow(1.0).child(
                                text("Code review").font(display_font(17.0)).color(k.c.text_base),
                            ),
                        )
                        .child(
                            el().key("cr-sort-btn")
                                .role("button")
                                .label(if s.review_sort == "newest" { "Sort: Newest".to_string() } else { "Sort: Recently updated".to_string() })
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .on_press(|s: &mut ShellState| { s.cr_sort_menu_open = !s.cr_sort_menu_open; })
                                .child(rune::icon(&crate::central_icons::CI_SORT, 12.0).color(if s.cr_sort_menu_open { k.c.text_base } else { k.c.text_muted })),
                        )
                        .child(el().key("cr-hgap0").w(8.0))
                        .child(
                            el().key("cr-filter-btn")
                                .role("button")
                                .label(if s.cr_filter_state != "open" { "Filter (1 active)".to_string() } else { "Filter".to_string() })
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .on_press(|s: &mut ShellState| { s.cr_filter_menu_open = !s.cr_filter_menu_open; })
                                .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_SLIDERS, 12.0).color(if s.cr_filter_state != "open" { k.c.text_base } else { k.c.text_muted })),
                        )
                        .child(el().key("cr-hgap").w(8.0))
                        .child(
                            el().key("cr-more-btn")
                                .role("button")
                                .label("More code review actions".to_string())
                                .size(20.0, 20.0)
                                .center()
                                .radius(5.0)
                                .on_press(|s: &mut ShellState| { s.cr_more_menu_open = !s.cr_more_menu_open; })
                                .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_DOTS, 12.0).color(k.c.text_muted)),
                        ),
                )
                .child(
                    row().key("cr-search")
                        .w_full()
                        .px(8.0)
                        .py(5.0)
                        .gap(6.0)
                        .items_center()
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 10.0).color(k.c.text_muted))
                        .child(
                            el().key("cr-search-input-wrap").grow(1.0).child(
                                rune::text_input(&s.cr_search_input, type_::LABEL)
                                    .key("cr-search-input")
                                    .grow(1.0)
                                    .placeholder("Search or paste a PR link", k.c.text_faint)
                                    .on_edit(|s: &mut ShellState| &mut s.cr_search_input)
                                    .into(),
                            ),
                        ),
                )
                .child(
                    row().key("cr-tabs")
                        .gap(12.0)
                        .items_center()
                        .child({
                            let pr_count = s.review_items.iter().filter(|r| r.kind == "pullRequest").count();
                            let issue_count = s.review_items.iter().filter(|r| r.kind == "issue").count();
                            let all_count = s.review_items.len();
                            let mut tabs_row = row().key("cr-kind-tabs-inner").items_center().gap(10.0);
                            for (tab, label, count) in [("all", "All", all_count), ("pullRequest", "PRs", pr_count), ("issue", "Issues", issue_count)] {
                                let active = s.review_kind_tab == tab;
                                let tname = tab.to_string();
                                tabs_row = tabs_row.child(
                                    el().key(format!("cr-kind-{tab}"))
                                        .role("button")
                                        .label(format!("{label}, {count}"))
                                        .px(7.0)
                                        .py(2.0)
                                        .radius(6.0)
                                        .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                                        .on_press(move |s: &mut ShellState| { s.review_kind_tab = tname.clone(); })
                                        .child(text(format!("{label}  {count}")).font(type_::LABEL).color(if active { k.c.text_base } else { k.c.text_muted })),
                                );
                            }
                            tabs_row
                        }),
                )
                .child(if s.cr_filter_state == "open" {
                    el().key("cr-chips-none").h(0.0).into()
                } else {
                    // upstream active filter chips: one per active filter, round X removes it,
                    // trailing plain Clear button.
                    let label = match s.cr_filter_state.as_str() {
                        "closed" => "Closed",
                        "merged" => "Merged",
                        _ => "Open",
                    };
                    row().key("cr-filter-chips")
                        .items_center()
                        .gap(6.0)
                        .child(
                            row().key("cr-chip-state")
                                .items_center()
                                .gap(4.0)
                                .pl(8.0)
                                .pr(4.0)
                                .py(2.0)
                                .radius(10.0)
                                .fill(k.c.layer_02)
                                .child(text(label).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_base))
                                .child(
                                    el().key("cr-chip-state-x")
                                        .role("button")
                                        .label(format!("Remove filter: {label}"))
                                        .size(14.0, 14.0)
                                        .center()
                                        .radius(7.0)
                                        .on_press(|s: &mut ShellState| { s.cr_filter_state = "open".into(); })
                                        .child(text("×").font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                                ),
                        )
                        .child(
                            el().key("cr-chips-clear")
                                .role("button")
                                .label("Clear".to_string())
                                .px(6.0)
                                .py(2.0)
                                .on_press(|s: &mut ShellState| { s.cr_filter_state = "open".into(); })
                                .child(text("Clear").font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                        )
                        .into()
                })
                .child(if s.review_items.is_empty() {
                    col().key("cr-empty")
                        .w_full()
                        .grow(1.0)
                        .pt(76.0)
                        .items_center()
                        .gap(6.0)
                        .child(
                            text("No projects yet")
                                .font(rune::TextStyle::new(14.0, 600.0).lh(21.0))
                                .color(k.c.text_base),
                        )
                        .child(
                            text("Code review lists pull requests and issues from the GitHub repositories of your projects.")
                                .w(222.0)
                                .wrap()
                                .align(rune::Align::Center)
                                .font(rune::TextStyle::new(13.0, 400.0).lh(17.9))
                                .color(k.c.text_muted),
                        )
                        .into()
                } else {
                    let mut list = col().key("cr-list").w_full().grow(1.0).gap(2.0);
                    let sort_epoch = |r: &crate::state::ReviewRow| -> i64 {
                        let iso = if s.review_sort == "updated" { r.updated_iso.as_str() } else { r.created_iso.as_str() };
                        crate::commands::parse_iso_seconds_pub(iso).unwrap_or(0)
                    };
                    let kind_match = |r: &crate::state::ReviewRow| -> bool {
                        s.review_kind_tab == "all" || r.kind == s.review_kind_tab
                    };
                    let state_match = |r: &crate::state::ReviewRow| -> bool {
                        match s.cr_filter_state.as_str() {
                            "open" => r.state.to_uppercase() == "OPEN",
                            "closed" => r.state.to_uppercase() == "CLOSED",
                            "merged" => r.state.to_uppercase() == "MERGED",
                            _ => true,
                        }
                    };
                    let query = s.cr_search_input.text.trim().to_lowercase();
                    let search_match = |r: &crate::state::ReviewRow| -> bool {
                        query.is_empty()
                            || r.title.to_lowercase().contains(&query)
                            || r.author.to_lowercase().contains(&query)
                            || format!("#{}", r.number) == query
                            || r.number.to_string() == query.trim_start_matches('#')
                    };
                    let mut pinned_rows: Vec<&crate::state::ReviewRow> = s.review_items.iter().filter(|r| r.pinned && kind_match(r) && state_match(r) && search_match(r)).collect();
                    let mut unpinned_rows: Vec<&crate::state::ReviewRow> = s.review_items.iter().filter(|r| !r.pinned && kind_match(r) && state_match(r) && search_match(r)).collect();
                    pinned_rows.sort_by(|a, b| sort_epoch(b).cmp(&sort_epoch(a)));
                    unpinned_rows.sort_by(|a, b| sort_epoch(b).cmp(&sort_epoch(a)));
                    if !pinned_rows.is_empty() {
                        list = list.child(
                            el().key("cr-sec-pinned").px(8.0).pt(2.0).pb(2.0).child(
                                text("Pinned").font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted),
                            ),
                        );
                    }
                    let ordered: Vec<&&crate::state::ReviewRow> = pinned_rows.iter().chain(unpinned_rows.iter()).collect();
                    let mut after_pins = false;
                    let total_rows = ordered.len();
                    let shown = s.review_rows_shown.min(total_rows);
                    let ordered: Vec<&&crate::state::ReviewRow> = ordered.into_iter().take(shown).collect();
                    for r in ordered {
                        if !after_pins && !r.pinned && !pinned_rows.is_empty() {
                            after_pins = true;
                            list = list.child(
                                el().key("cr-sec-all").px(8.0).pt(6.0).pb(2.0).child(
                                    text("All").font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted),
                                ),
                            );
                        }
                        let r = *r;
                        let (glyph, color) = review_row_glyph(r);
                        let row_key = format!("{}:{}:{}", r.project_id, r.repository, r.number);
                        let selected = s.review_selected.as_deref() == Some(row_key.as_str());
                        let sel_project = r.project_id.clone();
                        let sel_repo = r.repository.clone();
                        let sel_number = r.number;
                        let sel_kind = r.kind.clone();
                        list = list.child(
                            row().key(format!("cr-row-{}-{}", r.kind, r.number))
                                .fill(if selected { k.c.layer_02 } else { Color::TRANSPARENT })
                                .on_press(move |s: &mut ShellState| {
                                    let key = format!("{}:{}:{}", sel_project, sel_repo, sel_number);
                                    s.review_selected = Some(key);
                                    s.review_detail_body = String::new();
                                    s.review_detail_meta = String::new();
                                    s.review_comments = Vec::new();
                                    s.review_tab = "summary".into();
                                    s.review_diff = String::new();
                                    s.review_diff_state = "idle".into();
                                    crate::commands::send(crate::commands::ShellCommand::FetchReviewDetail(sel_project.clone(), sel_repo.clone(), sel_number, sel_kind.clone()));
                                })
                                .role("button")
                                .label(format!("#{} {}", r.number, r.title))
                                .w_full()
                                .px(8.0)
                                .py(6.0)
                                .radius(6.0)
                                .child(
                                    col().key(format!("cr-copy-{}", r.number))
                                        .grow(1.0)
                                        .gap(3.0)
                                        .child(text(truncate_chars(&r.title, 90)).font(rune::TextStyle::new(13.0, 500.0)).color(k.c.text_base).w_full().wrap())
                                        .child(
                                            row().key(format!("cr-meta-{}", r.number))
                                                .gap(6.0)
                                                .items_center()
                                                .child(rune::icon(glyph, 12.0).color(color))
                                                .child({
                                                    let initials: String = r.author.chars().filter(|c| c.is_alphabetic()).take(2).collect::<String>().to_uppercase();
                                                    el().key(format!("cr-avatar-{}", r.number))
                                                        .w(16.0).h(16.0).radius(8.0)
                                                        .fill(k.c.layer_02)
                                                        .center()
                                                        .child(text(initials).font(rune::TextStyle::new(8.0, 600.0)).color(k.c.text_muted))
                                                })
                                                .child(text(r.author.clone()).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted))
                                                .child(text("·").font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_faint))
                                                .child(text(crate::commands::relative_time_pub(if s.review_sort == "updated" { &r.updated_iso } else { &r.created_iso })).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted))
                                                .child(el().key(format!("cr-meta-flex-{}", r.number)).grow(1.0))
                                                .child(text(format!("#{}", r.number)).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_faint)),
                                        ),
                                )
                                .child({
                                    let pin_project = r.project_id.clone();
                                    let pin_repo = r.repository.clone();
                                    let pin_number = r.number;
                                    let pin_target = !r.pinned;
                                    el().key(format!("cr-pin-{}-{}", r.kind, r.number))
                                        .role("button")
                                        .label(if r.pinned { format!("Unpin #{}", r.number) } else { format!("Pin #{}", r.number) })
                                        .px(4.0)
                                        .py(2.0)
                                        .on_press(move |s: &mut ShellState| {
                                            let _ = s;
                                            crate::commands::send(crate::commands::ShellCommand::PinReview(pin_project.clone(), pin_repo.clone(), pin_number, pin_target));
                                        })
                                        .child(rune::icon(if r.pinned { &crate::central_icons::CI_PIN_FILLED } else { &crate::central_icons::CI_PIN }, 14.0).color(if r.pinned { k.c.text_base } else { k.c.text_faint }))
                                }),
                        );
                    }
                    if total_rows > shown {
                        list = list.child(
                            row().key("cr-show-more")
                                .role("button")
                                .label("Show more".to_string())
                                .px(10.0)
                                .py(5.0)
                                .radius(6.0)
                                .on_press(|s: &mut ShellState| { s.review_rows_shown += 10; })
                                .child(text("Show more").font(type_::LABEL).color(k.c.text_muted)),
                        );
                    } else if s.review_rows_shown > 10 {
                        list = list.child(
                            row().key("cr-show-less")
                                .role("button")
                                .label("Show less".to_string())
                                .px(10.0)
                                .py(5.0)
                                .radius(6.0)
                                .on_press(|s: &mut ShellState| { s.review_rows_shown = 10; })
                                .child(text("Show less").font(type_::LABEL).color(k.c.text_muted)),
                        );
                    }
                    list.into()
                }),
        )
        .child(
            col().key("cr-main")
                .grow(1.0)
                .center()
                .child(if s.review_selected.is_some() {
                    col().key("cr-detail-wrap")
                        .grow(1.0)
                        .h_full()
                        .scroll(rune::ScrollSpec { stick_bottom: false })
                        .pt(28.0)
                        .items_center()
                        .child(
                    row().key("cr-detail-split")
                        .gap(28.0)
                        .child(
                    col().key("cr-detail")
                        .w(520.0)
                        .gap(12.0)
                        .child(
                            row().key("cr-detail-row1")
                                .items_center()
                                .gap(8.0)
                                .child(
                                    row().key("cr-detail-pill")
                                        .items_center()
                                        .gap(6.0)
                                        .px(10.0)
                                        .py(3.0)
                                        .radius(12.0)
                                        .fill(match s.review_detail_state.as_str() {
                                            "open" => crate::theme::c("#22c55e").alpha(0.12),
                                            "merged" => crate::theme::c("#6366f1").alpha(0.12),
                                            _ => crate::theme::c("#808080").alpha(0.12),
                                        })
                                        .child(text(s.review_detail_state.clone()).font(rune::TextStyle::new(13.0, 500.0)).color(match s.review_detail_state.as_str() {
                                            "open" => crate::theme::c("#22c55e"),
                                            "merged" => crate::theme::c("#6366f1"),
                                            _ => k.c.text_muted,
                                        }))
                                )
                                .child(text(truncate_chars(&s.review_detail_repo_line, 60)).font(type_::LABEL).color(k.c.text_muted))
                                .child(el().key("cr-detail-row1-spacer").grow(1.0))
                                .child(if s.review_detail_state == "open" || s.review_detail_state == "closed" {
                                    let sel2 = s.review_selected.clone().unwrap_or_default();
                                    let act = if s.review_detail_state == "open" { "close" } else { "reopen" };
                                    let label = if s.review_detail_state == "open" { "Close" } else { "Reopen" };
                                    el().key("cr-close-btn")
                                        .role("button")
                                        .label(format!("{label} pull request"))
                                        .px(10.0)
                                        .py(4.0)
                                        .radius(12.0)
                                        .border(1.0, k.c.border_base)
                                        .on_press(move |_s: &mut ShellState| {
                                            let parts: Vec<&str> = sel2.splitn(3, ':').collect();
                                            if parts.len() == 3 {
                                                if let Ok(num) = parts[2].parse::<i64>() {
                                                    crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, act.into(), "pullRequest".into(), "merge".into()));
                                                }
                                            }
                                        })
                                        .child(text(label).font(rune::TextStyle::new(12.0, 500.0)).color(k.c.text_base))
                                        .into()
                                } else {
                                    el().key("cr-close-none").h(0.0).into()
                                })
                                .child({
                                    // upstream header trailing: external-link icon opens the PR on GitHub
                                    let sel3 = s.review_selected.clone().unwrap_or_default();
                                    el().key("cr-open-browser-btn")
                                        .role("button")
                                        .label("Open in external browser".to_string())
                                        .size(28.0, 28.0)
                                        .center()
                                        .on_press(move |_s: &mut ShellState| {
                                            let parts: Vec<&str> = sel3.splitn(3, ':').collect();
                                            if parts.len() == 3 {
                                                let url = format!("https://github.com/{}/pull/{}", parts[1], parts[2]);
                                                let _ = std::process::Command::new("open").arg(url).spawn();
                                            }
                                        })
                                        .child(rune::icon(&crate::central_icons::CI_EXTERNAL, 14.0).color(k.c.text_muted))
                                })
                                .child({
                                    el().key("cr-detail-more-btn")
                                        .role("button")
                                        .label("More actions".to_string())
                                        .size(28.0, 28.0)
                                        .center()
                                        .on_press(|s: &mut ShellState| {
                                            s.cr_detail_menu_open = !s.cr_detail_menu_open;
                                        })
                                        .child(text("⋯".to_string()).font(type_::LABEL).color(k.c.text_muted))
                                })
                                .child(el().key("cr-detail-row1-gap").w(6.0))
                                .child(if s.review_detail_state == "open" && !s.review_detail_is_draft {
                                    let sel = s.review_selected.clone().unwrap_or_default();
                                    el().key("cr-merge-btn")
                                        .role("button")
                                        .label("Merge pull request".to_string())
                                        .px(12.0)
                                        .py(4.0)
                                        .radius(12.0)
                                        .fill(if s.ui_dark_theme() { crate::theme::c("#f0f0f0") } else { crate::theme::c("#1a1a1a") })
                                        .on_press(move |_s: &mut ShellState| {
                                            let parts: Vec<&str> = sel.splitn(3, ':').collect();
                                            if parts.len() == 3 {
                                                if let Ok(num) = parts[2].parse::<i64>() {
                                                    crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, "merge".into(), "pullRequest".into(), "merge".into()));
                                                }
                                            }
                                        })
                                        .child(text("Merge").font(rune::TextStyle::new(12.0, 500.0)).color(if s.ui_dark_theme() { crate::theme::c("#1a1a1a") } else { crate::theme::c("#f0f0f0") }))
                                        .into()
                                } else {
                                    el().key("cr-merge-none").h(0.0).into()
                                })
                                .child(if s.review_detail_state == "open" && !s.review_detail_is_draft {
                                    // upstream split button: chevron half opens Merge actions (merge/squash/rebase)
                                    el().key("cr-merge-chevron-btn")
                                        .role("button")
                                        .label("Merge actions".to_string())
                                        .px(6.0)
                                        .py(4.0)
                                        .radius(12.0)
                                        .fill(if s.ui_dark_theme() { crate::theme::c("#f0f0f0") } else { crate::theme::c("#1a1a1a") })
                                        .on_press(|s: &mut ShellState| {
                                            s.cr_merge_menu_open = !s.cr_merge_menu_open;
                                        })
                                        .child(text("⌄".to_string()).font(rune::TextStyle::new(12.0, 500.0)).color(if s.ui_dark_theme() { crate::theme::c("#1a1a1a") } else { crate::theme::c("#f0f0f0") }))
                                        .into()
                                } else {
                                    el().key("cr-merge-chevron-none").h(0.0).into()
                                })
                        )
                        .child(text(s.review_detail_title.clone()).font(rune::TextStyle::new(22.0, 600.0)).color(k.c.text_base).w(520.0).wrap())
                        .child(text(truncate_chars(&format!("{} · {} · {}", s.review_detail_author, s.review_detail_created, s.review_detail_branches), 110)).font(type_::LABEL).color(k.c.text_muted).w(520.0).wrap())
                        .child(if s.review_labels.is_empty() {
                            el().key("cr-labels-empty").h(0.0).into()
                        } else {
                            let mut lr = row().key("cr-labels").items_center().gap(6.0);
                            for (li, label) in s.review_labels.iter().enumerate() {
                                lr = lr.child(
                                    row().key(format!("cr-label-{li}"))
                                        .items_center()
                                        .gap(5.0)
                                        .px(8.0)
                                        .py(2.0)
                                        .radius(4.0)
                                        .border(1.0, k.c.layer_02)
                                        .child(text(label.clone()).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                                );
                            }
                            lr.into()
                        })
                        .child({
                            // upstream GitHubItemTabs (page order): Summary / Changes / Timeline
                            let mut tr = row().key("cr-detail-tabs").items_center().gap(2.0).pt(4.0);
                            let diffstat = format!(" +{} -{}", 0, 0);
                            let _ = diffstat;
                            for tab in ["summary", "changes", "timeline"] {
                                let label = match tab {
                                    "summary" => "Summary",
                                    "changes" => "Changes",
                                    _ => "Timeline",
                                };
                                let active = s.review_tab == tab;
                                let tname = tab.to_string();
                                let tproj = s.review_selected.clone().unwrap_or_default();
                                tr = tr.child(
                                    el().key(format!("cr-tab-page-{tab}"))
                                        .role("button")
                                        .label(label.to_string())
                                        .px(10.0)
                                        .py(4.0)
                                        .radius(6.0)
                                        .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
                                        .on_press(move |s: &mut ShellState| {
                                            s.review_tab = tname.clone();
                                            if tname == "changes" && s.review_diff_state == "idle" {
                                                let parts: Vec<&str> = tproj.splitn(3, ':').collect();
                                                if parts.len() == 3 {
                                                    if let Ok(num) = parts[2].parse::<i64>() {
                                                        s.review_diff_state = "loading".into();
                                                        crate::commands::send(crate::commands::ShellCommand::FetchReviewDiff(parts[0].to_string(), parts[1].to_string(), num));
                                                    }
                                                }
                                            }
                                        })
                                        .child(text(label.to_string()).font(type_::LABEL).color(if active { k.c.text_base } else { k.c.text_muted })),
                                );
                            }
                            tr
                        })
                        .child(if s.review_tab != "summary" {
                            el().key("cr-summary-hidden").h(0.0).into()
                        } else {
                            rune_kit::Markdown::new(s.review_detail_body.clone()).build(k).into()
                        })
                        .child(if s.review_tab != "summary" {
                            el().key("cr-comments-hidden").h(0.0).into()
                        } else {
                        {
                            let mut cs = col().key("cr-comments").w_full().gap(0.0).pt(16.0);
                            cs = cs.child(
                                row().key("cr-comments-head")
                                    .items_center()
                                    .gap(6.0)
                                    .pb(8.0)
                                    .child(text("Comments").font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
                                    .child(text(format!("{}", s.review_comments.len())).font(type_::LABEL).color(k.c.text_muted)),
                            );
                            if s.review_comments.is_empty() {
                                cs = cs.child(text("No comments").font(type_::LABEL).color(k.c.text_muted).pb(8.0));
                            }
                            for (ci, cm) in s.review_comments.iter().enumerate() {
                                cs = cs.child(
                                    col().key(format!("cr-comment-{ci}"))
                                        .w_full()
                                        .gap(4.0)
                                        .py(8.0)
                                        .child(
                                            row().key(format!("cr-comment-{ci}-meta"))
                                                .items_center()
                                                .gap(6.0)
                                                .child(text(cm.author.clone()).font(rune::TextStyle::new(13.0, 500.0)).color(k.c.text_base))
                                                .child(text(cm.reltime.clone()).font(type_::LABEL).color(k.c.text_muted)),
                                        )
                                        .child(rune_kit::Markdown::new(cm.body.clone()).build(k)),
                                );
                            }
                            cs = cs.child(
                                row().key("cr-comment-composer")
                                    .w_full()
                                    .items_center()
                                    .gap(8.0)
                                    .pt(8.0)
                                    .child(
                                        el().key("cr-comment-input-wrap")
                                            .grow(1.0)
                                            .px(10.0)
                                            .py(6.0)
                                            .radius(8.0)
                                            .border(1.0, k.c.border_base)
                                            .child(
                                                rune::text_input(&s.review_comment_input, type_::LABEL)
                                                    .key("cr-comment-input")
                                                    .grow(1.0)
                                                    .placeholder("Add a comment", k.c.text_muted)
                                                    .on_edit(|s: &mut ShellState| &mut s.review_comment_input)
                                                    .on_submit(|s: &mut ShellState, _tx| {
                                                        let body = s.review_comment_input.text.clone();
                                                        if !body.trim().is_empty() {
                                                            s.review_comment_input = rune::TextEdit::new("");
                                                            if let Some(sel) = s.review_selected.clone() {
                                                                let parts: Vec<&str> = sel.splitn(3, ':').collect();
                                                                if parts.len() == 3 {
                                                                    if let Ok(num) = parts[2].parse::<i64>() {
                                                                        crate::commands::send(crate::commands::ShellCommand::ReviewCommentPost(parts[0].to_string(), parts[1].to_string(), num, body, "pullRequest".into()));
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    })
                                                    .into(),
                                            ),
                                    )
                                    .child(
                                        el().key("cr-comment-send")
                                            .role("button")
                                            .label("Comment".to_string())
                                            .px(12.0)
                                            .py(5.0)
                                            .radius(8.0)
                                            .fill(k.c.layer_02)
                                            .on_press(|s: &mut ShellState| {
                                                let body = s.review_comment_input.text.clone();
                                                if !body.trim().is_empty() {
                                                    s.review_comment_input = rune::TextEdit::new("");
                                                    if let Some(sel) = s.review_selected.clone() {
                                                        let parts: Vec<&str> = sel.splitn(3, ':').collect();
                                                        if parts.len() == 3 {
                                                            if let Ok(num) = parts[2].parse::<i64>() {
                                                                crate::commands::send(crate::commands::ShellCommand::ReviewCommentPost(parts[0].to_string(), parts[1].to_string(), num, body, "pullRequest".into()));
                                                            }
                                                        }
                                                    }
                                                }
                                            })
                                            .child(text("Comment").font(rune::TextStyle::new(12.0, 500.0)).color(k.c.text_base)),
                                    ),
                            );
                            cs
                        }
                        })
                        .child(if s.review_tab == "changes" {
                            // upstream PullRequestCodeTab: banner when truncated, meta line, split diff
                            let mut dv = col().key("cr-diff").w_full().gap(4.0).pt(8.0);
                            if s.review_diff_state == "loading" || s.review_diff_state == "idle" {
                                dv = dv.child(text("Loading pull request diff…").font(type_::LABEL).color(k.c.text_muted));
                            } else if s.review_diff_state == "unavailable" {
                                dv = dv.child(text("The pull request diff is unavailable.").font(type_::LABEL).color(k.c.text_muted));
                            } else if s.review_diff.trim().is_empty() {
                                dv = dv.child(text("This pull request has no file changes.").font(type_::LABEL).color(k.c.text_muted));
                            } else {
                                if s.review_diff_truncated {
                                    dv = dv.child(text("Diff exceeded 8 MiB and was truncated.").font(type_::LABEL).color(crate::theme::c("#eab308")));
                                }
                                for (li, line) in s.review_diff.lines().take(4000).enumerate() {
                                    let (color, bold) = if line.starts_with("diff --git") {
                                        (k.c.text_base, 600.0)
                                    } else if line.starts_with("@@") {
                                        (crate::theme::c("#6366f1"), 400.0)
                                    } else if line.starts_with('+') {
                                        (crate::theme::c("#22c55e"), 400.0)
                                    } else if line.starts_with('-') {
                                        (crate::theme::c("#ef4444"), 400.0)
                                    } else {
                                        (k.c.text_muted, 400.0)
                                    };
                                    dv = dv.child(
                                        el().key(format!("cr-diff-line-{li}"))
                                            .w_full()
                                            .child(text(truncate_chars(line, 180)).font(rune::TextStyle::new(11.0, bold)).color(color)),
                                    );
                                }
                            }
                            dv.into()
                        } else if s.review_tab == "timeline" {
                            // upstream PullRequestTimelineTab: vertical rail of events
                            let mut tl = col().key("cr-timeline").w_full().gap(10.0).pt(8.0);
                            let mut events: Vec<(String, String)> = Vec::new();
                            events.push((format!("{} opened this pull request", s.review_detail_author), s.review_detail_created.clone()));
                            for cm in s.review_comments.iter() {
                                events.push((format!("{} commented", cm.author), cm.reltime.clone()));
                            }
                            if s.review_detail_state == "merged" {
                                events.push(("Pull request merged".to_string(), String::new()));
                            } else if s.review_detail_state == "closed" {
                                events.push(("Pull request closed".to_string(), String::new()));
                            }
                            for (ei, (title, rel)) in events.iter().enumerate() {
                                tl = tl.child(
                                    row().key(format!("cr-tl-{ei}"))
                                        .items_center()
                                        .gap(8.0)
                                        .child(el().key(format!("cr-tl-{ei}-dot")).w(7.0).h(7.0).radius(4.0).fill(k.c.layer_02).border(1.0, k.c.border_base))
                                        .child(text(title.clone()).font(type_::LABEL).color(k.c.text_base))
                                        .child(text(rel.clone()).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_faint)),
                                );
                            }
                            tl.into()
                        } else {
                            el().key("cr-tab-empty").h(0.0).into()
                        })
                        )
                        .child({
                            // upstream GitHubItemPageBody aside: Merge status / Comments / Reviews / Checks
                            let mut asi = col().key("cr-aside")
                                .w(200.0)
                                .gap(16.0)
                                .pt(4.0);
                            let merge_line = if s.review_detail_state == "merged" {
                                "Merged".to_string()
                            } else if s.review_detail_state == "closed" {
                                "Closed".to_string()
                            } else if s.review_detail_is_draft {
                                "Draft".to_string()
                            } else if s.review_detail_mergeable.to_uppercase().contains("CONFLICT") {
                                format!("Conflicts with {}", s.review_detail_base)
                            } else if s.review_detail_mergeable.to_uppercase().contains("MERGEABLE") {
                                "Can merge without conflicts".to_string()
                            } else {
                                "Merge status unknown".to_string()
                            };
                            let merge_color = if merge_line == "Merged" || merge_line.starts_with("Can merge") {
                                crate::theme::c("#22c55e")
                            } else if merge_line.starts_with("Conflicts") {
                                crate::theme::c("#ef4444")
                            } else {
                                k.c.text_muted
                            };
                            let mut sec = col().key("cr-aside-merge").gap(4.0);
                            sec = sec.child(text("Merge status").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            sec = sec.child(
                                row().key("cr-aside-merge-line")
                                    .items_center()
                                    .gap(6.0)
                                    .child(el().key("cr-aside-merge-dot").w(7.0).h(7.0).radius(4.0).fill(merge_color))
                                    .child(text(merge_line).font(type_::LABEL).color(k.c.text_base).w(170.0).wrap()),
                            );
                            asi = asi.child(sec);
                            let mut sec = col().key("cr-aside-comments").gap(4.0);
                            sec = sec.child(text("Comments").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            let n = s.review_comments.len();
                            sec = sec.child(text(if n == 0 { "No comments".to_string() } else if n == 1 { "1 comment".to_string() } else { format!("{n} comments") }).font(type_::LABEL).color(k.c.text_base));
                            asi = asi.child(sec);
                            let mut sec = col().key("cr-aside-reviews").gap(4.0);
                            sec = sec.child(text("Reviews").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            if s.review_detail_reviewers.is_empty() {
                                sec = sec.child(text("No reviews").font(type_::LABEL).color(k.c.text_base));
                            } else {
                                for rv in s.review_detail_reviewers.iter() {
                                    sec = sec.child(text(rv.clone()).font(type_::LABEL).color(k.c.text_base));
                                }
                            }
                            asi = asi.child(sec);
                            let mut sec = col().key("cr-aside-checks").gap(4.0);
                            sec = sec.child(text("Checks").font(rune::TextStyle::new(11.0, 500.0)).color(k.c.text_faint));
                            if s.review_checks.is_empty() {
                                sec = sec.child(text("No checks").font(type_::LABEL).color(k.c.text_base));
                            }
                            let total_checks = s.review_checks.len();
                            let mut shown = 0usize;
                            for (ci3, (cname, cstatus)) in s.review_checks.iter().enumerate() {
                                let collapsed = !s.review_checks_expanded && shown >= 6;
                                if collapsed { break; }
                                shown += 1;
                                let dot = match cstatus.as_str() {
                                    "success" => crate::theme::c("#22c55e"),
                                    "failure" => crate::theme::c("#ef4444"),
                                    "pending" => crate::theme::c("#eab308"),
                                    _ => k.c.text_faint,
                                };
                                sec = sec.child(
                                    row().key(format!("cr-aside-check-{ci3}"))
                                        .items_center()
                                        .gap(6.0)
                                        .py(1.0)
                                        .child(el().key(format!("cr-aside-check-{ci3}-dot")).w(6.0).h(6.0).radius(3.0).fill(dot))
                                        .child(text(truncate_chars(cname, 26)).font(type_::LABEL).color(k.c.text_base)),
                                );
                            }
                            if total_checks > 6 {
                                let more_label = if s.review_checks_expanded { "Show fewer".to_string() } else { format!("View more ({})", total_checks - 6) };
                                sec = sec.child(
                                    el().key("cr-aside-checks-more")
                                        .role("button")
                                        .label(more_label.clone())
                                        .py(2.0)
                                        .on_press(|s: &mut ShellState| { s.review_checks_expanded = !s.review_checks_expanded; })
                                        .child(text(more_label).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted)),
                                );
                            }
                            asi = asi.child(sec);
                            asi
                        }),
                        )
                        .into()
                } else {
                    col().key("cr-main-inner")
                        .items_center()
                        .gap(6.0)
                        .child(rune::icon(&rail_icons::RAIL_CODEREVIEW, 20.0).color(k.c.text_faint))
                        .child(text("Select a pull request or issue").font(rune::TextStyle::new(13.5, 600.0)).color(k.c.text_base))
                        .child(
                            text("Choose one from the sidebar to review it")
                                .font(type_::LABEL)
                                .color(k.c.text_faint),
                        )
                        .into()
                }),
        )
        .into()
}

fn open_automation_dialog(s: &mut ShellState) {
    s.automation_dialog_open = true;
}

fn list_section_surface(
    key: &str,
    title: &str,
    new_label: &str,
    empty_sidebar: &str,
    sidebar_sections: &[&str],
    main_icon: Option<&'static rune::Icon>,
    main_title: &str,
    main_body: &str,
    main_button: Option<&str>,
    new_action: Option<fn(&mut ShellState)>,
    with_sidebar: bool,
    dark: bool,
    k: &Kit,
) -> El {
    // shared upstream shape: narrow sub-sidebar (title, new-action row, empty list)
    // plus a centered main pane prompting the first action.
    // upstream empty state: glyph inside a thin circle outline, bold title in the
    // base text color, centered wrapping caption, black-pill action button.
    let dark_btn = if dark { "#f5f5f5" } else { "#0e0e0e" };
    let light_btn_text = if dark { "#0e0e0e" } else { "#f5f5f5" };
    let mut main_col = col().key(format!("{key}-main-inner"))
        .items_center()
        .pb(48.0)
        .gap(6.0)
        .child(if let Some(ic) = main_icon {
            // upstream: plain muted glyph, no circle (automations empty state)
            el().key(format!("{key}-icon-plain"))
                .center()
                .child(rune::icon(ic, 24.0).color(k.c.text_muted))
                .into()
        } else {
            el().key(format!("{key}-icon-none")).h(0.0).into()
        })
        .child(el().key(format!("{key}-icon-gap")).h(2.0))
        .child(text(main_title.to_string()).font(rune::TextStyle::new(14.0, 600.0)).color(k.c.text_base))
        .child(
            text(main_body.to_string()).font(type_::LABEL).color(k.c.text_muted).w(310.0).wrap().align(rune::Align::Center),
        );
    if let Some(btn) = main_button {
        let mut button = el().key(format!("{key}-main-btn"))
            .role("button")
            .label(btn)
            .px(12.0)
            .py(5.0)
            .radius(7.0)
            .fill(crate::theme::c(dark_btn))
            .child(
                text(btn.to_string())
                    .font(type_::LABEL)
                    .color(crate::theme::c(light_btn_text)),
            );
        if let Some(action) = new_action {
            button = button.on_press(action);
        }
        main_col = main_col
            .child(el().key(format!("{key}-btn-gap")).h(6.0))
            .child(button);
    }
    row().key(key)
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(if !with_sidebar {
            el().key(format!("{key}-sidebar-none")).w(0.0).into()
        } else {
            col().key(format!("{key}-sidebar"))
                .w(240.0)
                .h_full()
                .fill(if dark { crate::theme::c("#151515") } else { crate::theme::c("#f7f7f7") })
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .px(14.0)
                .py(14.0)
                .gap(10.0)
                .child(
                    row().key(format!("{key}-header"))
                        .w_full()
                        .items_center()
                        .child(
                            text(title.to_string()).font(rune::TextStyle::new(14.0, 600.0)).color(k.c.text_base),
                        ),
                )
                .child({
                    let mut new_row = row().key(format!("{key}-new"))
                        .role("button")
                        .label(new_label)
                        .gap(8.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 12.0).color(k.c.text_muted))
                        .child(text(new_label.to_string()).font(type_::LABEL).color(k.c.text_muted));
                    if let Some(action) = new_action {
                        new_row = new_row.on_press(action);
                    }
                    new_row
                })
                .child(el().key(format!("{key}-gap")).h(6.0))
                .child(if empty_sidebar.is_empty() {
                    el().key(format!("{key}-noempty")).h(0.0).into()
                } else {
                    col().key(format!("{key}-empty-wrap"))
                        .w_full()
                        .pt(18.0)
                        .items_center()
                        .child(
                            text(empty_sidebar.to_string()).font(type_::LABEL).color(k.c.text_faint),
                        )
                        .into()
                })
                .children(sidebar_sections.iter().map(|sec| {
                    el().key(format!("{key}-sec-{sec}"))
                        .w_full()
                        .px(2.0)
                        .pt(8.0)
                        .child(
                            text(sec.to_string()).font(type_::LABEL).color(k.c.text_muted),
                        )
                        .into()
                })).into()
        })
        .child(
            col().key(format!("{key}-main"))
                .grow(1.0)
                .center()
                .child(main_col),
        )
        .into()
}

fn automation_status_icon<'a>(status: &str, enabled: bool) -> (&'static rune::Icon, &'static str) {
    if !enabled {
        return (&crate::central_icons::CI_PAUSE, "paused");
    }
    match status {
        "running" | "claimed" | "pending" | "waiting-for-approval" => (&crate::central_icons::CI_LOADING_CIRCLE, "running"),
        "succeeded" => (&crate::central_icons::CI_CIRCLE_CHECK, "succeeded"),
        "failed" | "cancelled" | "interrupted" => (&crate::central_icons::CI_EXCLAMATION_CIRCLE, "failed"),
        _ => (&crate::central_icons::CI_CLOCK, "scheduled"),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    // rune does not ellipsize; overflowing text would spill outside the sidebar
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() { format!("{collected}\u{2026}") } else { collected }
}

fn automation_row_ui(a: &crate::state::AutomationRow, active: bool, k: &Kit) -> El {
    let id = a.id.clone();
    let row_name = a.name.clone();
    let row_prompt = a.prompt.clone();
    let row_unread = a.unread;
    let row_run_id = a.run_id.clone();
    let (icon, icon_kind) = automation_status_icon(&a.status, a.enabled);
    let icon_color = match icon_kind {
        "succeeded" => crate::theme::c("#22c55e"),
        "failed" => crate::theme::c("#f59e0b"),
        "running" => crate::theme::c("#3b82f6"),
        "paused" => k.c.text_muted,
        _ => k.c.text_base,
    };
    let title_color = if a.enabled { k.c.text_base } else { k.c.text_muted };
    let detail_color = if a.enabled { k.c.text_muted } else { k.c.text_faint };
    let icon_el: El = if a.status == "running" {
        motion::spin_stepped(
            el().key(format!("automation-icon-{}", a.id))
                .pt(2.0)
                .child(rune::icon(icon, 16.0).color(icon_color)),
        )
    } else {
        el().key(format!("automation-icon-{}", a.id))
            .pt(2.0)
            .child(rune::icon(icon, 16.0).color(icon_color))
    };
    motion::interactive_row(
        row().key(format!("automation-row-{}", a.id))
            .role("button")
            .label(a.name.clone())
            .w_full()
            .px(8.0)
            .py(6.0)
            .gap(8.0)
            .radius(6.0)
            .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
            .child(icon_el),
        k.c.layer_02,
    )
        .child(
            col().key(format!("automation-copy-{}", a.id))
                .grow(1.0)
                .gap(2.0)
                .child(text(truncate_chars(&a.name, 30)).font(rune::TextStyle::new(13.0, 400.0)).color(title_color))
                .child(text(truncate_chars(&a.detail, 34)).font(rune::TextStyle::new(12.0, 400.0)).color(detail_color)),
        )
        .child(if a.unread {
            el().key(format!("automation-unread-{}", a.id))
                .size(6.0, 6.0)
                .radius(3.0)
                .fill(k.c.text_accent)
                .into()
        } else {
            el().key(format!("automation-unread-none-{}", a.id)).w(0.0).h(0.0).into()
        })
        .on_press(move |s: &mut ShellState| {
            s.automation_selected = Some(id.clone());
            s.automation_edit_name = rune::TextEdit::new(&row_name);
            s.automation_edit_prompt = rune::TextEdit::new(&row_prompt);
            if row_unread && !row_run_id.is_empty() {
                crate::commands::send(crate::commands::ShellCommand::MarkAutomationRunRead(row_run_id.clone(), false));
            }
        })
        .into()
}

fn automation_detail_row(key: &str, label: &str, value: El, k: &Kit) -> El {
    row().key(format!("automation-detail-row-{key}"))
        .w_full()
        .px(6.0)
        .py(6.0)
        .items_center()
        .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_muted))
        .child(el().key(format!("automation-detail-row-spacer-{key}")).grow(1.0))
        .child(value)
        .into()
}

fn automation_detail_text(key: &str, label: &str, value: String, muted: bool, k: &Kit) -> El {
    automation_detail_row(
        key,
        label,
        text(value).font(type_::LABEL).color(if muted { k.c.text_muted } else { k.c.text_base }),
        k,
    )
}

fn automation_detail_group(key: &str, title: &str, rows: Vec<El>, k: &Kit) -> El {
    col().key(format!("automation-group-{key}"))
        .w_full()
        .gap(2.0)
        .child(
            el().key(format!("automation-group-title-{key}"))
                .w_full()
                .px(6.0)
                .pb(4.0)
                .child(text(title.to_string()).font(type_::LABEL).color(k.c.text_faint)),
        )
        .children(rows)
        .into()
}

fn automation_detail_page(a: &crate::state::AutomationRow, s: &ShellState, dark: bool, k: &Kit) -> El {
    let status_label = if a.enabled { "Active" } else { "Paused" };
    let status_dot = if a.enabled { crate::theme::c("#10b981") } else { crate::theme::c("#f59e0b") };
    let status_value = row().key("automation-status-value")
        .items_center()
        .gap(6.0)
        .child(el().key("automation-status-value-dot").size(7.0, 7.0).radius(4.0).fill(status_dot))
        .child(text(status_label.to_string()).font(type_::LABEL).color(k.c.text_base))
        .into();
    let project_name = s.projects.iter()
        .find(|p| p.id == a.project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "Unknown project".to_string());
    let automation_id = a.id.clone();
    let delete_automation_id = a.id.clone();
    let automation_enabled = a.enabled;
    let run_automation_id = a.id.clone();
    let worktree = match a.worktree_mode.as_str() {
        "local" => "Local",
        "worktree" => "Worktree",
        _ => "Auto",
    };
    let mode = match a.mode.as_str() {
        "heartbeat" => "Heartbeat",
        "dedicated" => "Dedicated thread",
        _ => "Standalone",
    };
    let runtime = match a.runtime_mode.as_str() {
        "full-access" => "Full access",
        _ => "Approval required",
    };
    let status_rows = vec![
        automation_detail_row("status", "Status", status_value, k),
        automation_detail_text("next-run", "Next run", if a.enabled { a.next_run_display.clone() } else { "—".into() }, true, k),
        automation_detail_text("last-ran", "Last ran", a.last_run_display.clone(), true, k),
    ];
    let detail_rows = vec![
        automation_detail_text("runs-in", "Runs in", worktree.to_string(), false, k),
        automation_detail_text("project", "Project", project_name, false, k),
        automation_detail_text("repeats", "Repeats", a.cadence.clone(), false, k),
        automation_detail_text("mode", "Mode", mode.to_string(), false, k),
        automation_detail_text("runtime", "Runtime mode", runtime.to_string(), false, k),
    ];
    let memory_text = if a.memory.trim().is_empty() { "No persistent memory yet.".to_string() } else { a.memory.clone() };
    let memory_box = el().key("automation-memory-box")
        .w_full()
        .px(10.0)
        .py(8.0)
        .radius(6.0)
        .fill(k.c.layer_02)
        .child(text(memory_text).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted).w(280.0).wrap())
        .into();
    let status_label = |st: &str| match st {
        "succeeded" => "Completed",
        "failed" => "Failed",
        "cancelled" => "Cancelled",
        "interrupted" => "Interrupted",
        "running" => "Running",
        "claimed" => "Starting",
        "waiting-for-approval" => "Waiting for approval",
        "pending" | "queued" => "Queued",
        _ => "Skipped",
    };
    let mut run_rows: Vec<El> = Vec::new();
    if a.runs.is_empty() {
        run_rows.push(
            el().key("automation-no-runs")
                .w_full()
                .px(6.0)
                .py(4.0)
                .child(text("No runs yet.".to_string()).font(type_::LABEL).color(k.c.text_muted))
                .into(),
        );
    } else {
        for r in &a.runs {
            let mut summary = if r.summary.is_empty() { r.time_display.clone() } else { format!("{} · {}", r.summary, r.time_display) };
            // rune text does not ellipsize; the right panel fits roughly 30 chars at
            // label size once the status prefix and action button are accounted for.
            if summary.chars().count() > 20 {
                summary = summary.chars().take(17).collect::<String>() + "…";
            }
            let live = matches!(r.status.as_str(), "pending" | "queued" | "claimed" | "running" | "waiting-for-approval");
            let rid = r.id.clone();
            let mut row_el = row().key(format!("automation-run-row-{}", r.id))
                .w_full()
                .px(6.0)
                .py(6.0)
                .gap(8.0)
                .items_center()
                .child({
                    let (icon, icon_kind) = automation_status_icon(&r.status, true);
                    let icon_color = match icon_kind {
                        "succeeded" => crate::theme::c("#22c55e"),
                        "failed" => crate::theme::c("#f59e0b"),
                        "running" => crate::theme::c("#3b82f6"),
                        _ => k.c.text_muted,
                    };
                    rune::icon(icon, 15.0).color(icon_color)
                })
                .child(
                    el().key(format!("automation-run-label-{}", r.id)).grow(1.0).child(
                        text(format!("{} · {}", status_label(&r.status), summary)).font(type_::LABEL).color(k.c.text_base),
                    ),
                );
            if live {
                row_el = row_el.child(
                    el().key(format!("automation-run-cancel-{}", r.id))
                        .role("button")
                        .label("Cancel run")
                        .size(20.0, 20.0)
                        .center()
                        .radius(4.0)
                        .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            let _ = s;
                            crate::commands::send(crate::commands::ShellCommand::CancelAutomationRun(rid.clone()));
                        }),
                );
            } else {
                let toggle_rid = r.id.clone();
                let target_unread = !r.unread;
                let toggle_label = if r.unread { "Read" } else { "Unread" };
                row_el = row_el.child(
                    el().key(format!("automation-run-readtoggle-{}", r.id))
                        .role("button")
                        .label(toggle_label)
                        .px(4.0)
                        .h(20.0)
                        .center()
                        .radius(4.0)
                        .child(text(toggle_label).font(rune::TextStyle::new(11.0, 400.0)).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            let _ = s;
                            crate::commands::send(crate::commands::ShellCommand::MarkAutomationRunRead(toggle_rid.clone(), target_unread));
                        }),
                );
                let archive_rid = r.id.clone();
                row_el = row_el.child(
                    el().key(format!("automation-run-archive-{}", r.id))
                        .role("button")
                        .label("Archive run")
                        .size(20.0, 20.0)
                        .center()
                        .radius(4.0)
                        .child(rune::icon(&crate::central_icons::CI_ARCHIVE, 13.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            let _ = s;
                            crate::commands::send(crate::commands::ShellCommand::ArchiveAutomationRun(archive_rid.clone()));
                        }),
                );
            }
            let thread_id = r.thread_id.clone();
            if !thread_id.is_empty() {
                row_el = row_el.on_press(move |s: &mut ShellState| {
                    let _ = s;
                    crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id.clone()));
                });
            }
            run_rows.push(row_el.into());
        }
    }

    row().key("automation-detail")
        // rune does not propagate the parent's grow width into nested rows; the
        // default 1200pt window leaves 910pt here after rail + automations sidebar.
        .w(910.0)
        .h_full()
        .child(
            col().key("automation-detail-left")
                .w(590.0)
                .h_full()
                .child(
                    row().key("automation-detail-breadcrumb")
                        .w_full()
                        .h(52.0)
                        .px(16.0)
                        .items_center()
                        .gap(6.0)
                        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                        .child(text("Automations".to_string()).font(rune::TextStyle::new(13.0, 400.0)).color(k.c.text_muted))
                        .child(rune::icon(&crate::central_icons::CI_CHEVRON_RIGHT_SMALL, 14.0).color(k.c.text_muted))
                        .child(text(a.name.clone()).font(rune::TextStyle::new(13.0, 500.0)).color(k.c.text_base)),
                )
                .child(
                    col().key("automation-detail-main")
                        .w_full()
                        .px(32.0)
                        .pt(48.0)
                        .gap(16.0)
                        .child(
                            col().key("automation-detail-heading-fields")
                                .w(526.0)
                                .gap(12.0)
                                .child(
                                    rune::text_input(&s.automation_edit_name, rune::TextStyle::new(24.0, 400.0))
                                        .key("automation-edit-name")
                                        .w(526.0)
                                        .color(k.c.text_base)
                                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                        .placeholder("Automation title", k.c.text_muted)
                                        .on_edit(|s: &mut ShellState| &mut s.automation_edit_name)
                                        .on_submit(|s: &mut ShellState, _tx| {
                                            if let Some(id) = s.automation_selected.clone() {
                                                let name = s.automation_edit_name.text.clone();
                                                let prompt = s.automation_edit_prompt.text.clone();
                                                crate::commands::send(crate::commands::ShellCommand::UpdateAutomationFields(id, name, prompt));
                                            }
                                        })
                                )
                                .child(
                                    rune::text_input(&s.automation_edit_prompt, rune::TextStyle::new(15.0, 400.0))
                                        .key("automation-edit-prompt")
                                        .w(526.0)
                                        .color(k.c.text_muted)
                                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                        .placeholder("Add prompt", k.c.text_muted)
                                        .on_edit(|s: &mut ShellState| &mut s.automation_edit_prompt)
                                        .on_submit(|s: &mut ShellState, _tx| {
                                            if let Some(id) = s.automation_selected.clone() {
                                                let name = s.automation_edit_name.text.clone();
                                                let prompt = s.automation_edit_prompt.text.clone();
                                                crate::commands::send(crate::commands::ShellCommand::UpdateAutomationFields(id, name, prompt));
                                            }
                                        })
                                )
                                .child(text("Run on this computer. Keep Synara running on that computer.".to_string()).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted))
                                .child(el().key("automation-save-status-space").h(16.0)),
                        ),
                ),
        )
        .child(
            col().key("automation-detail-right")
                .w(320.0)
                .h_full()
                .child(
                    row().key("automation-detail-actions")
                        .w_full()
                        .h(52.0)
                        .px(16.0)
                        .items_center()
                        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                        .child(el().key("automation-actions-spacer").grow(1.0))
                        .child(
                            el().key("automation-pause-button")
                                .role("button")
                                .label(if a.enabled { "Pause" } else { "Resume" })
                                .size(28.0, 28.0)
                                .center()
                                .radius(6.0)
                                .child(rune::icon(if a.enabled { &crate::central_icons::CI_PAUSE } else { &crate::central_icons::CI_PLAY }, 16.0).color(k.c.text_muted))
                                .on_press(move |s: &mut ShellState| {
                                    let _ = s;
                                    crate::commands::send(crate::commands::ShellCommand::SetAutomationEnabled(automation_id.clone(), !automation_enabled));
                                }),
                        )
                        .child(
                            el().key("automation-delete-button")
                                .role("button")
                                .label("Delete")
                                .size(28.0, 28.0)
                                .center()
                                .radius(6.0)
                                .child(rune::icon(&crate::central_icons::CI_TRASH_CAN_SIMPLE, 16.0).color(k.c.text_muted))
                                .on_press(move |s: &mut ShellState| {
                                    s.automation_delete_confirm = Some(delete_automation_id.clone());
                                }),
                        )
                        .child(
                            row().key("automation-run-now")
                                .role("button")
                                .label("Run now")
                                .px(10.0)
                                .py(5.0)
                                .gap(5.0)
                                .items_center()
                                .radius(7.0)
                                .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                                .child(rune::icon(&crate::central_icons::CI_PLAY, 13.0).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })))
                                .child(text("Run now".to_string()).font(type_::LABEL).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })))
                                .on_press(move |s: &mut ShellState| {
                                    let _ = s;
                                    crate::commands::send(crate::commands::ShellCommand::RunAutomationNow(run_automation_id.clone()));
                                }),
                        ),
                )
                .child(
                    col().key("automation-detail-panel")
                        .w_full()
                        .grow(1.0)
                        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
                        .px(16.0)
                        .py(32.0)
                        .gap(24.0)
                        .child(automation_detail_group("status", "Status", status_rows, k))
                        .child(automation_detail_group("details", "Details", detail_rows, k))
                        .child(automation_detail_group("memory", "Memory", vec![memory_box], k))
                        .child(automation_detail_group("runs", "Previous runs", run_rows, k)),
                ),
        )
        .into()
}

fn automation_section(label: &str, rows: Vec<El>, k: &Kit) -> El {
    if rows.is_empty() {
        return el().key(format!("automation-section-none-{label}")).w(0.0).h(0.0).into();
    }
    col().key(format!("automation-section-{label}"))
        .w_full()
        .gap(2.0)
        .child(
            el().key(format!("automation-section-label-{label}"))
                .w_full()
                .h(28.0)
                .px(8.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_muted)),
        )
        .children(rows)
        .into()
}

fn automations_surface(s: &ShellState, dark: bool, k: &Kit) -> El {
    if s.automations.is_empty() {
        return list_section_surface(
            "automations",
            "Automations",
            "New automation",
            "No automations yet",
            &[],
            Some(&rune_kit::glyphs::CLOCK),
            "Automations",
            "Pick an automation in the panel to see its runs, or schedule a new one.",
            Some("New automation"),
            Some(open_automation_dialog),
            true,
            dark,
            k,
        );
    }

    let active_rows: Vec<El> = s.automations.iter()
        .filter(|a| a.enabled)
        .map(|a| automation_row_ui(a, s.automation_selected.as_deref() == Some(a.id.as_str()), k))
        .collect();
    let paused_rows: Vec<El> = s.automations.iter()
        .filter(|a| !a.enabled)
        .map(|a| automation_row_ui(a, s.automation_selected.as_deref() == Some(a.id.as_str()), k))
        .collect();

    let selected = s.automation_selected.as_deref()
        .and_then(|id| s.automations.iter().find(|a| a.id == id));
    let main_content: El = if let Some(a) = selected {
        automation_detail_page(a, s, dark, k)
    } else {
        col().key("automations-main-inner")
            .items_center()
            .gap(6.0)
            .child(rune::icon(&rune_kit::glyphs::CLOCK, 30.0).color(k.c.text_muted))
            .child(el().key("automations-icon-gap").h(4.0))
            .child(text("Automations".to_string()).font(type_::TITLE).color(k.c.text_base))
            .child(
                text("Pick an automation in the panel to see its runs, or schedule a new one.".to_string())
                    .font(rune::TextStyle::new(13.0, 400.0).lh(18.0))
                    .color(k.c.text_muted)
                    .w(320.0)
                    .wrap()
                    .align(rune::Align::Center),
            )
            .into()
    };

    row().key("automations")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col().key("automations-sidebar")
                .w(240.0)
                .h_full()
                .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
                .px(10.0)
                .py(10.0)
                .gap(6.0)
                .child(
                    row().key("automations-header")
                        .w_full()
                        .items_center()
                        .child(
                            row().key("automations-title-row")
                                .gap(4.0)
                                .items_center()
                                .child(text("Automations".to_string()).font(display_font(17.0)).color(k.c.text_base))
                                .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted)),
                        )
                        .child(el().key("automations-header-spacer").grow(1.0))
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 11.0).color(k.c.text_muted)),
                )
                .child(
                    row().key("automations-new")
                        .role("button")
                        .gap(6.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 11.0).color(k.c.text_base))
                        .child(text("New automation".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_dialog_open = true;
                        }),
                )
                .child(el().key("automations-gap").h(6.0))
                .child(automation_section("Active", active_rows, k))
                .child(automation_section("Paused", paused_rows, k)),
        )
        .child(if selected.is_some() {
            col().key("automations-main")
                .grow(1.0)
                .child(main_content)
                .into()
        } else {
            col().key("automations-main")
                .grow(1.0)
                .center()
                .child(main_content)
                .into()
        })
        .into()
}


fn design_surface(s: &ShellState, dark: bool, k: &Kit) -> El {
    if s.billing_access == "granted" || s.canvas.unlocked_local {
        return crate::design_canvas::design_editor_surface(s, k);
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
                        .pb(22.0)
                        .items_center()
                        .gap(8.0)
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
                                        .pin(Some(4.0), Some(13.0), None, None),
                                )
                                .child(
                                    el().key("design-icon-back-r")
                                        .size(30.0, 30.0)
                                        .radius(7.0)
                                        .border(1.0, k.c.border_base)
                                        .fill(k.c.layer_01)
                                        .pin(Some(22.0), Some(13.0), None, None),
                                )
                                .child(
                                    el().key("design-icon")
                                        .size(36.0, 36.0)
                                        .radius(8.0)
                                        .border(1.0, k.c.border_base)
                                        .fill(k.c.layer_01)
                                        .center()
                                        .pin(Some(10.0), Some(0.0), None, None)
                                        .child(rune::icon(&crate::central_icons::CI_COLOR_PALETTE, 18.0).color(k.c.text_base)),
                                ),
                        )
                        .child(el().key("design-gap").h(12.0))
                        .child(
                            text("Synara Design is part of Synara Alto (Pro)".to_string())
                                .font(rune::TextStyle::new(14.0, 600.0).lh(21.0))
                                .color(k.c.text_base),
                        )
                        .child(el().key("design-gap-td").h(0.0))
                        .child(
                            text("Design with your agents beside the chat. Your\ndesigns stay saved and come back when Alto\n(Pro) is active on this computer\u{2019}s account.".to_string())
                                .font(rune::TextStyle::new(13.0, 400.0).lh(17.9))
                                .color(k.c.text_muted)
                                .w(384.0)
                                .wrap()
                                .align(rune::Align::Center),
                        )
                        .child(el().key("design-gap2").h(14.0))
                        .child(
                            row().key("design-actions")
                                .gap(8.0)
                                .items_center()
                                .child(
                                    el().key("design-upgrade")
                                        .role("button")
                                        .label("Upgrade to Alto (Pro)".to_string())
                                        .px(12.0)
                                        .py(5.0)
                                        .radius(10.0)
                                        .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                                        .child(
                                            text("Upgrade to Alto (Pro)".to_string())
                                                .font(type_::LABEL)
                                                .color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })),
                                        )
                                        .on_press(|s: &mut ShellState| {
                                            s.surface = "settings".into();
                                            s.settings_section = "alto".into();
                                            crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                                        }),
                                )
                                .child(
                                    el().key("design-open-local")
                                        .role("button")
                                        .label("Open local canvas".to_string())
                                        .px(12.0)
                                        .py(5.0)
                                        .radius(10.0)
                                        .fill(k.c.layer_01)
                                        .border(1.0, k.c.border_base)
                                        .hover_fill(k.c.layer_02)
                                        .child(
                                            text("Open local canvas".to_string())
                                                .font(type_::LABEL)
                                                .color(k.c.text_muted),
                                        )
                                        .on_press(|s: &mut ShellState| {
                                            s.canvas.unlocked_local = true;
                                            crate::commands::send(crate::commands::ShellCommand::CanvasList);
                                        }),
                                ),
                        ),
                ),
        )
        .child(el().key("design-flex2").grow(1.0))
        .into()
}

fn plugin_library_preferred_provider(s: &ShellState) -> String {
    let active_thread = s
        .selected_thread
        .as_deref()
        .and_then(|thread_id| s.threads.iter().find(|thread| thread.id == thread_id));
    if let Some(provider) = active_thread
        .and_then(|thread| thread.model_selection.get("provider"))
        .and_then(serde_json::Value::as_str)
        .filter(|provider| !provider.is_empty())
    {
        return provider.to_string();
    }
    let active_project = active_thread
        .and_then(|thread| {
            s.projects
                .iter()
                .find(|project| project.id == thread.project_id)
        })
        .or_else(|| s.projects.first());
    active_project
        .and_then(|project| project.default_model_selection.get("provider"))
        .and_then(serde_json::Value::as_str)
        .filter(|provider| !provider.is_empty())
        .unwrap_or("codex")
        .to_string()
}

fn plugin_library_provider_label(provider: &str) -> &'static str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "droid" => "Droid",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "devin" => "Devin",
        "omp" => "Oh My Pi",
        _ => "Provider",
    }
}

fn plugin_library_provider_order() -> [&'static str; 10] {
    ["codex", "claudeAgent", "cursor", "antigravity", "grok", "droid", "opencode", "pi", "devin", "omp"]
}

fn plugin_library_provider_icon(provider: &str) -> &'static rune::Icon {
    if provider == "codex" {
        return &crate::central_icons::CI_HAMMER;
    }
    provider_glyph(match provider { "claudeAgent" => "claude", other => other })
}

fn plugin_library_capability<'a>(s: &'a ShellState, provider: &str) -> Option<&'a state::ProviderCapabilityRow> {
    s.plugin_capabilities.iter().find(|row| row.provider == provider)
}

fn plugin_library_supports(s: &ShellState, provider: &str, tab: &str) -> bool {
    plugin_library_capability(s, provider)
        .map(|row| if tab == "plugins" { row.plugins } else { row.skills })
        .unwrap_or(false)
}

fn plugin_library_effective_provider(s: &ShellState) -> String {
    let selected = s.plugins_provider_filter.as_str();
    let selected_enabled = !s.disabled_providers.iter().any(|disabled| disabled == selected);
    if selected_enabled && plugin_library_supports(s, selected, &s.plugins_tab) {
        return selected.to_string();
    }
    let enabled_order: Vec<&str> = plugin_library_provider_order()
        .iter()
        .copied()
        .filter(|provider| !s.disabled_providers.iter().any(|disabled| disabled == provider))
        .collect();
    let fallback_order: Vec<String> = if s.plugins_tab == "skills" {
        let preferred = plugin_library_preferred_provider(s);
        let mut order = Vec::new();
        if !s.disabled_providers.iter().any(|disabled| disabled == &preferred) {
            order.push(preferred.clone());
        }
        order.extend(
            enabled_order
                .iter()
                .filter(|provider| **provider != preferred)
                .map(|provider| (*provider).to_string()),
        );
        order
    } else {
        enabled_order.iter().map(|provider| (*provider).to_string()).collect()
    };
    fallback_order
        .iter()
        .find(|provider| plugin_library_supports(s, provider, &s.plugins_tab))
        .cloned()
        .or_else(|| fallback_order.first().cloned())
        .unwrap_or_else(|| selected.to_string())
}

fn plugin_library_normalize_text(value: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in value.chars() {
        if matches!(ch, ':' | '/' | '_' | '-') || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.extend(ch.to_lowercase());
    }
    out
}

fn plugin_library_compact_text(value: &str) -> String {
    value.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn plugin_library_subsequence_score(value: &str, query: &str) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    let value_chars: Vec<char> = value.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let mut query_index = 0usize;
    let mut first_match_index = None;
    let mut previous_match_index = None;
    let mut gap_penalty = 0usize;

    for (value_index, ch) in value_chars.iter().enumerate() {
        if *ch != query_chars[query_index] {
            continue;
        }
        if first_match_index.is_none() {
            first_match_index = Some(value_index);
        }
        if let Some(previous) = previous_match_index {
            gap_penalty += value_index - previous - 1;
        }
        previous_match_index = Some(value_index);
        query_index += 1;
        if query_index == query_chars.len() {
            let length_penalty = (value_chars.len() - query_chars.len()).min(64);
            return Some(first_match_index? * 2 + gap_penalty * 4 + length_penalty);
        }
    }
    None
}

fn plugin_library_token_coverage_score(value: &str, query: &str) -> Option<usize> {
    let tokens: Vec<&str> = query.split(' ').filter(|token| !token.is_empty()).collect();
    if tokens.len() <= 1 {
        return None;
    }
    let mut offset = 0usize;
    let mut total_distance = 0usize;
    for token in tokens {
        let index = value.get(offset..)?.find(token).map(|position| position + offset)?;
        total_distance += index - offset;
        offset = index + token.len();
    }
    Some(total_distance)
}

fn plugin_library_text_score(value: &str, query: &str, allow_fuzzy: bool) -> Option<usize> {
    if query.is_empty() {
        return Some(0);
    }
    if value.is_empty() {
        return None;
    }
    let compact_value = plugin_library_compact_text(value);
    let compact_query = plugin_library_compact_text(query);
    if value == query || compact_value == compact_query {
        return Some(0);
    }
    if value.starts_with(query) || compact_value.starts_with(&compact_query) {
        return Some(10);
    }
    let words: Vec<&str> = value.split(' ').filter(|word| !word.is_empty()).collect();
    if let Some(index) = words.iter().position(|word| word.starts_with(query)) {
        return Some(20 + index);
    }
    if let Some(index) = value.find(&format!(" {query}")) {
        return Some(30 + index);
    }
    if let Some(index) = value.find(query) {
        return Some(40 + index);
    }
    if let Some(score) = plugin_library_token_coverage_score(value, query) {
        return Some(80 + score);
    }
    if !allow_fuzzy {
        return None;
    }
    plugin_library_subsequence_score(&compact_value, &compact_query).map(|score| 120 + score)
}

fn plugin_library_search_score(normalized_query: &str, fields: &[(&str, usize)]) -> Option<usize> {
    if normalized_query.is_empty() {
        return Some(0);
    }
    let mut best_score = None;
    for (value, weight) in fields {
        let normalized_value = plugin_library_normalize_text(value);
        let Some(score) = plugin_library_text_score(&normalized_value, normalized_query, *weight == 0) else {
            continue;
        };
        let weighted = weight + score;
        if best_score.is_none_or(|best| weighted < best) {
            best_score = Some(weighted);
        }
    }
    best_score
}

fn plugin_library_ranked<'a, T>(
    items: &'a [T],
    normalized_query: &str,
    fields_for_item: impl Fn(&T) -> Vec<(&str, usize)>,
) -> Vec<&'a T> {
    let mut ranked: Vec<(usize, usize, &T)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            plugin_library_search_score(normalized_query, &fields_for_item(item))
                .map(|score| (score, index, item))
        })
        .collect();
    ranked.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

fn plugin_library_name_hue(name: &str) -> f32 {
    let mut hash = 0i32;
    for unit in name.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(unit as i32);
    }
    (hash.unsigned_abs() % 360) as f32
}

fn plugin_library_hsl(hue: f32, saturation: f32, lightness: f32) -> Color {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let hue_segment = hue / 60.0;
    let x = chroma * (1.0 - ((hue_segment % 2.0) - 1.0).abs());
    let (red, green, blue) = if hue_segment < 1.0 {
        (chroma, x, 0.0)
    } else if hue_segment < 2.0 {
        (x, chroma, 0.0)
    } else if hue_segment < 3.0 {
        (0.0, chroma, x)
    } else if hue_segment < 4.0 {
        (0.0, x, chroma)
    } else if hue_segment < 5.0 {
        (x, 0.0, chroma)
    } else {
        (chroma, 0.0, x)
    };
    let offset = lightness - chroma / 2.0;
    let to_byte = |value: f32| ((value + offset) * 255.0).round().clamp(0.0, 255.0) as u8;
    rune::color::hex(&format!("#{:02x}{:02x}{:02x}", to_byte(red), to_byte(green), to_byte(blue)))
        .unwrap_or(Color::TRANSPARENT)
}

fn plugin_library_brand_key(value: &str) -> String {
    value.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

pub(crate) fn plugin_library_section_title(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() { "Unknown".to_string() } else { trimmed.to_string() }
}

fn plugin_library_paper_pixels() -> &'static rune::Pixels {
    use std::sync::OnceLock;
    static PIXELS: OnceLock<rune::Pixels> = OnceLock::new();
    PIXELS.get_or_init(|| {
        let (w, h, rgba) = rune_image::png_rgba_bytes(include_bytes!("../assets/brand-paper.png"))
            .expect("paper brand png");
        rune::Pixels::from_rgba(w, h, rgba)
    })
}

fn plugin_library_brand_tile(key: String, accent: &str, k: &Kit) -> El {
    let mut tile = el().key(key)
        .size(44.0, 44.0)
        .radius(14.0)
        .center()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_base);
    if !accent.is_empty() {
        tile = tile.box_shadow(rune::Shadow {
            spread: 0.5,
            color: crate::theme::c(accent).alpha(0x25 as f32 / 255.0),
            ..rune::Shadow::default()
        });
    }
    tile
}

fn plugin_library_plugin_glyph(key: String, row: &state::PluginCatalogRow, seed: &str, k: &Kit) -> El {
    if !row.logo.is_empty() && !row.logo_failed {
        let mut artwork = el().key(format!("{key}-logo-artwork")).size(24.0, 24.0);
        if let Some(pixels) = &row.logo_pixels {
            artwork = artwork.pixels_fit(pixels, rune::SurfaceFit::Fit);
        }
        return plugin_library_brand_tile(key, &row.brand_color, k)
            .child(artwork)
            .into();
    }
    for candidate in [&row.composer_icon, &row.display_name, &row.name] {
        let brand_key = plugin_library_brand_key(candidate);
        if brand_key.is_empty() {
            continue;
        }
        if brand_key == "paper" {
            return plugin_library_brand_tile(key.clone(), &row.brand_color, k)
                .child(
                    el().key(format!("{key}-paper-artwork"))
                        .size(20.0, 20.0)
                        .pixels_fit(plugin_library_paper_pixels(), rune::SurfaceFit::Fit),
                )
                .into();
        }
        if let Some((icon, hex)) = crate::brand_icons::named(&brand_key) {
            let ink = if crate::brand_icons::readable(hex) { crate::theme::c(hex) } else { k.c.text_base };
            return plugin_library_brand_tile(key, &row.brand_color, k)
                .child(rune::icon(icon, 20.0).color(ink))
                .into();
        }
    }
    plugin_library_glyph_accent(key, &crate::central_icons::CI_PUZZLE, seed, &row.brand_color)
}

static PLUGIN_LIBRARY_ALERT_CIRCLE: rune::Icon = rune::Icon {
    name: "plugin-library-alert-circle",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 8v4"/><path d="M12 16h.01"/></g>"#,
};

static PLUGIN_LIBRARY_LIST_CHECKS: rune::Icon = rune::Icon {
    name: "plugin-library-list-checks",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 5.5l1.5 1.5l2.5 -2.5"/><path d="M3.5 11.5l1.5 1.5l2.5 -2.5"/><path d="M3.5 17.5l1.5 1.5l2.5 -2.5"/><path d="M11 6h9"/><path d="M11 12h9"/><path d="M11 18h9"/></g>"#,
};

static PLUGIN_LIBRARY_CHECK: rune::Icon = rune::Icon {
    name: "plugin-library-check",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12l5 5l10 -10"/></g>"#,
};

fn plugin_library_glyph(key: String, icon: &'static rune::Icon, seed: &str) -> El {
    plugin_library_glyph_accent(key, icon, seed, "")
}

fn plugin_library_glyph_accent(key: String, icon: &'static rune::Icon, seed: &str, accent: &str) -> El {
    let hue = plugin_library_name_hue(seed);
    let (start, end, ring) = if accent.is_empty() {
        (
            plugin_library_hsl(hue, 0.55, 0.30),
            plugin_library_hsl(hue, 0.45, 0.18),
            plugin_library_hsl(hue, 0.40, 0.30).alpha(0.35),
        )
    } else {
        let accent_color = crate::theme::c(accent);
        (
            accent_color.alpha(0xcc as f32 / 255.0),
            accent_color.alpha(0x77 as f32 / 255.0),
            accent_color.alpha(0x35 as f32 / 255.0),
        )
    };
    el().key(key)
        .size(44.0, 44.0)
        .radius(14.0)
        .center()
        .linear_gradient(145.0f32.to_radians(), [(0.0, start), (1.0, end)])
        .box_shadow(rune::Shadow {
            spread: 0.5,
            color: ring,
            ..rune::Shadow::default()
        })
        .child(rune::icon(icon, 20.0).color(Color::WHITE.alpha(0.80)))
        .into()
}

fn plugin_library_installed(installed: bool, key: String, k: &Kit) -> El {
    if !installed {
        return el().key(key).w(0.0).into();
    }
    el().key(key)
        .size(28.0, 28.0)
        .radius(8.0)
        .center()
        .border(1.0, k.c.text_base.alpha(0.06))
        .child(rune::icon(&PLUGIN_LIBRARY_CHECK, 14.0).color(k.c.text_base.alpha(0.45)))
        .into()
}

fn plugin_library_skeleton_row(key: String) -> El {
    let transparent = Color::WHITE.alpha(0.0);
    let highlight = Color::WHITE.alpha(0.04);
    let sweep = rune::LoopSpec::slide(2.0, [-1.0, 0.0], [4.0, 0.0]).easing(rune::Easing::LINEAR);
    el().key(key.clone())
        .w_full()
        .h(68.0)
        .radius(12.0)
        .fill(Color::WHITE.alpha(0.04))
        .clip_rounded(12.0)
        .child(
            el().key(format!("{key}-highlight"))
                .w_frac(0.25)
                .h_full()
                .linear_gradient(
                    120.0f32.to_radians(),
                    [
                        (0.0, transparent),
                        (0.4, transparent),
                        (0.5, highlight),
                        (0.6, transparent),
                        (1.0, transparent),
                    ],
                )
                .looping(sweep),
        )
        .into()
}

fn plugin_library_empty(title: &str, description: &str, k: &Kit) -> El {
    col().key(format!("plugin-empty-{title}"))
        .w_full()
        .min_h(160.0)
        .center()
        .radius(12.0)
        .border(1.0, k.c.border_base)
        .border_dash(4.0, 3.0)
        .fill(k.c.bg_base.alpha(0.40))
        .px(20.0)
        .py(24.0)
        .child(
            col().key(format!("plugin-empty-copy-{title}"))
                .w_full()
                .max_w(384.0)
                .items_center()
                .gap(4.0)
                .child(text(title.to_string()).font(rune::TextStyle::new(14.0, 500.0).lh(19.25)).color(k.c.text_base))
                .child(text(description.to_string()).font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).wrap()),
        )
        .into()
}

fn plugin_library_row(key: String, title: String, description: String, glyph: El, installed: bool, k: &Kit) -> El {
    row().key(key.clone())
        .w_full()
        .min_h(68.0)
        .px(12.0)
        .py(12.0)
        .gap(12.0)
        .items_center()
        .radius(12.0)
        .hover_fill(k.c.layer_01)
        .child(glyph)
        .child(
            col().key(format!("{key}-copy"))
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(title).font(rune::TextStyle::new(14.0, 600.0).lh(19.25)).color(k.c.text_base).truncate())
                .child(text(description).font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).truncate()),
        )
        .child(plugin_library_installed(installed, format!("{key}-installed"), k))
        .into()
}

fn plugins_surface(s: &ShellState, k: &Kit, win_w: f32) -> El {
    let query = if s.plugins_tab == "plugins" {
        plugin_library_normalize_text(&s.plugins_search_input.text)
    } else {
        plugin_library_normalize_text(&s.skills_search_input.text)
    };
    let effective_provider = plugin_library_effective_provider(s);
    let provider_label = plugin_library_provider_label(&effective_provider);
    let supported = s.plugins_tab == "mods"
        || plugin_library_supports(s, &effective_provider, &s.plugins_tab);
    let any_enabled_provider = plugin_library_provider_order()
        .iter()
        .any(|provider| !s.disabled_providers.iter().any(|disabled| disabled == provider));

    let mut tabs = row().key("plugins-tabs").gap(12.0).items_center();
    for (tab_id, tab_label) in [("plugins", "Plugins"), ("skills", "Skills"), ("mods", "Mods")] {
        let active = s.plugins_tab == tab_id;
        let tab_value = tab_id.to_string();
        tabs = tabs.child(
            col().key(format!("plugins-tab-{tab_id}"))
                .role("button")
                .label(tab_label)
                .checked(active)
                .h(40.0)
                .px(4.0)
                .justify_center()
                .child(
                    text(tab_label)
                        .font(rune::TextStyle::new(14.0, 500.0))
                        .color(if active { k.c.text_base } else { k.c.text_muted }),
                )
                .child(el().key(format!("plugins-tab-line-{tab_id}")).h(2.0).w_full().fill(if active { k.c.text_base } else { Color::TRANSPARENT }))
                .on_press(move |s: &mut ShellState| {
                    if s.plugins_tab != tab_value {
                        s.plugins_tab = tab_value.clone();
                        crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                    }
                }),
        );
    }

    let mut provider_pills = row().key("plugins-provider-pills")
        .gap(2.0)
        .items_center()
        .px(2.0)
        .py(2.0)
        .radius(9999.0)
        .fill(k.c.bg_base.alpha(0.60))
        .border(1.0, k.c.border_base);
    for provider in plugin_library_provider_order() {
        if s.disabled_providers.iter().any(|p| p == provider) {
            continue;
        }
        let capability = plugin_library_capability(s, provider);
        let disabled = capability.map(|row| !row.plugins && !row.skills).unwrap_or(true);
        let active = effective_provider == provider;
        let hovered = s.plugin_provider_hover == provider;
        let ink = if active {
            k.c.bg_base
        } else if disabled {
            k.c.text_faint
        } else if hovered {
            k.c.text_base
        } else {
            k.c.text_muted
        };
        let provider_value = provider.to_string();
        let label = plugin_library_provider_label(provider);
        let mut pill = row().key(format!("plugin-provider-{provider}"))
            .role("button")
            .label(label)
            .checked(active)
            .h(28.0)
            .px(10.0)
            .gap(6.0)
            .items_center()
            .radius(9999.0)
            .disabled(disabled)
            .opacity(if disabled { 0.35 } else { 1.0 })
            .fill(if active { k.c.text_base } else { Color::TRANSPARENT })
            .child(rune::icon(plugin_library_provider_icon(provider), 14.0).color(ink))
            .child(text(label).font(type_::LABEL_MEDIUM).color(ink));
        if active {
            pill = pill.shadow(1.0, 2.0, Color::BLACK.alpha(0.05));
        }
        if !disabled {
            let hover_provider = provider_value.clone();
            pill = pill
                .hover_fill(if active { k.c.text_base } else { k.c.layer_02 })
                .on_hover_change(move |s: &mut ShellState, inside, _tx| {
                    if inside {
                        s.plugin_provider_hover = hover_provider.clone();
                    } else if s.plugin_provider_hover == hover_provider {
                        s.plugin_provider_hover.clear();
                    }
                })
                .on_press(move |s: &mut ShellState| {
                    s.plugins_provider_filter = provider_value.clone();
                    if let Some(cap) = plugin_library_capability(s, &provider_value) {
                        if s.plugins_tab == "plugins" && !cap.plugins && cap.skills {
                            s.plugins_tab = "skills".into();
                        } else if s.plugins_tab == "skills" && !cap.skills && cap.plugins {
                            s.plugins_tab = "plugins".into();
                        }
                    }
                    crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                });
        }
        provider_pills = provider_pills.child(pill);
    }

    let header = row().key("plugins-topbar")
        .w_full()
        .px(if win_w < 640.0 { 16.0 } else { 24.0 })
        .gap(12.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(tabs)
        .child(
            el().key("plugins-provider-scroll")
                .grow(1.0)
                .min_w(0.0)
                .scroll_x()
                .child(
                    row().key("plugins-provider-scroll-content")
                        .w_full()
                        .child(el().key("plugins-topbar-spacer").grow(1.0))
                        .child(provider_pills),
                ),
        );

    let provider_in_enabled_order = plugin_library_provider_order()
        .iter()
        .any(|provider| *provider == effective_provider)
        && !s.disabled_providers.iter().any(|provider| provider == &effective_provider);
    let hero = row().key("plugins-hero")
        .w_full()
        .py(40.0)
        .justify_center()
        .child(
            text(if provider_in_enabled_order { format!("Make {provider_label} work your way") } else { "Plugins and skills".to_string() })
                .font(rune::TextStyle::new(28.0, 600.0))
                .color(k.c.text_base),
        );

    let search_focus_key = if s.plugins_tab == "plugins" { "plugins-search-input" } else { "skills-search-input" };
    let search_focused = if s.plugins_tab == "plugins" {
        s.plugins_search_input.focused
    } else {
        s.skills_search_input.focused
    };
    let search_input = if s.plugins_tab == "plugins" {
        rune::text_input(&s.plugins_search_input, type_::LABEL)
            .key("plugins-search-input")
            .label("Search plugins")
            .placeholder("Search plugins", k.c.text_faint)
            .grow(1.0)
            .font(rune::TextStyle::new(13.0, 400.0).lh(17.875))
            .disabled(!any_enabled_provider)
            .on_edit(|s: &mut ShellState| &mut s.plugins_search_input)
    } else {
        rune::text_input(&s.skills_search_input, type_::LABEL)
            .key("skills-search-input")
            .label("Search skills")
            .placeholder("Search skills", k.c.text_faint)
            .grow(1.0)
            .font(rune::TextStyle::new(13.0, 400.0).lh(17.875))
            .disabled(!any_enabled_provider)
            .on_edit(|s: &mut ShellState| &mut s.skills_search_input)
    };
    let search = row().key("plugins-search-center")
        .w_full()
        .px(24.0)
        .justify_center()
        .child(
            row().key("plugins-search-box")
                .w_full()
                .max_w(624.0)
                .min_h(32.0)
                .pl(11.0)
                .items_center()
                .radius(12.0)
                .opacity(if any_enabled_provider { 1.0 } else { 0.64 })
                .fill(k.c.bg_base.alpha(0.70))
                .border(1.0, if search_focused { k.c.text_base.alpha(0.16) } else { k.c.border_base })
                .focus_within_ring(2.0, 0.0, k.c.border_focus)
                .shadow(1.0, 2.0, Color::BLACK.alpha(0.05))
                .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                    if any_enabled_provider {
                        tx.focus(search_focus_key, false);
                    }
                })
                .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 16.0).color(k.c.text_faint))
                .child(
                    el().key("plugins-search-input-padding")
                        .grow(1.0)
                        .px(12.0)
                        .py(6.0)
                        .child(search_input),
                ),
        );

    let has_plugin_warnings = (s.plugins_tab == "skills" && s.plugins_workspace_missing) || !s.plugins_warnings.is_empty();
    let mut warnings = col().key("plugins-warnings").w_full().gap(6.0).px(24.0).pb(16.0).items_center();
    if s.plugins_tab == "skills" && s.plugins_workspace_missing {
        warnings = warnings.child(
            row().key("plugin-warning-workspace")
                .w_full()
                .max_w(624.0)
                .px(12.0)
                .py(10.0)
                .gap(8.0)
                .radius(12.0)
                .fill(crate::theme::c("#f59e0b").alpha(0.06))
                .border(1.0, crate::theme::c("#f59e0b").alpha(0.20))
                .child(rune::icon(&PLUGIN_LIBRARY_ALERT_CIRCLE, 14.0).color(crate::theme::c("#f59e0b")))
                .child(text("Skills need a workspace path. Open a project or thread first.").font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).wrap()),
        );
    }
    for (index, warning) in s.plugins_warnings.iter().enumerate() {
        warnings = warnings.child(
            row().key(format!("plugin-warning-{index}"))
                .w_full()
                .max_w(624.0)
                .px(12.0)
                .py(10.0)
                .gap(8.0)
                .radius(12.0)
                .fill(crate::theme::c("#f59e0b").alpha(0.06))
                .border(1.0, crate::theme::c("#f59e0b").alpha(0.20))
                .child(rune::icon(&PLUGIN_LIBRARY_ALERT_CIRCLE, 14.0).color(crate::theme::c("#f59e0b")))
                .child(text(warning.clone()).font(rune::TextStyle::new(13.0, 400.0).lh(17.875)).color(k.c.text_muted).wrap()),
        );
    }

    let mut body = col().key("plugins-body").w_full().px(if win_w < 640.0 { 12.0 } else { 20.0 }).pb(40.0).gap(24.0);
    if s.plugins_tab == "mods" {
        body = body.child(crate::mods_ui::render_mods_catalog(s, k, &query));
    } else if !supported {
        let noun = if s.plugins_tab == "plugins" { "Plugins" } else { "Skills" };
        let (title, description) = if !any_enabled_provider {
            (
                "No enabled providers".to_string(),
                "Enable a provider in Settings → Providers to browse plugins and skills.".to_string(),
            )
        } else {
            (
                format!("{noun} unavailable for {provider_label}"),
                if s.plugins_tab == "plugins" { "This provider does not expose plugin discovery.".to_string() } else { "This provider does not expose skill discovery.".to_string() },
            )
        };
        body = body.child(row().key("plugins-unsupported-center").w_full().justify_center().child(
            el().key("plugins-unsupported-width").w_full().max_w(672.0).child(plugin_library_empty(&title, &description, k)),
        ));
    } else if s.plugins_loading && if s.plugins_tab == "plugins" { s.plugin_rows.is_empty() } else { s.skill_rows.is_empty() } {
        let mut skeletons = col().key("plugin-skeletons").w_full().gap(4.0);
        for index in 0..6 {
            skeletons = skeletons.child(plugin_library_skeleton_row(format!("plugin-skeleton-{index}")));
        }
        body = body.child(skeletons);
    } else if s.plugins_tab == "plugins" {
        let visible: Vec<&state::PluginCatalogRow> = plugin_library_ranked(&s.plugin_rows, &query, |row| vec![
            (row.name.as_str(), 0),
            (row.display_name.as_str(), 0),
            (row.short_description.as_str(), 200),
            (row.category.as_str(), 200),
            (row.developer_name.as_str(), 200),
        ]);
        if visible.is_empty() {
            body = body.child(row().key("plugins-empty-center").w_full().justify_center().child(
                el().key("plugins-empty-width").w_full().max_w(672.0).child(plugin_library_empty(
                    "No installed plugins found",
                    "This view only shows plugins already available in your Codex setup.",
                    k,
                )),
            ));
        } else {
            let mut sections: Vec<String> = Vec::new();
            for row in &visible {
                if !sections.iter().any(|key| key == &row.marketplace_path) {
                    sections.push(row.marketplace_path.clone());
                }
            }
            for marketplace_path in sections {
                let rows: Vec<&state::PluginCatalogRow> = visible.iter().copied().filter(|row| row.marketplace_path == marketplace_path).collect();
                let title = rows.first().map(|row| plugin_library_section_title(&row.marketplace_name)).unwrap_or_else(|| "Unknown".into());
                let mut section = col().key(format!("plugin-section-{marketplace_path}")).w_full();
                section = section.child(text(title).font(rune::TextStyle::new(15.0, 600.0)).color(k.c.text_base).px(12.0).pb(4.0).pt(8.0));
                let columns = if win_w < 640.0 { 1 } else { 2 };
                for pair in rows.chunks(columns) {
                    let mut line = row().key(format!("plugin-section-row-{}", pair[0].id)).w_full();
                    for item in pair {
                        line = line.child(el().key(format!("plugin-cell-{}", item.id)).grow(1.0).min_w(0.0).child(plugin_library_row(
                            format!("plugin-row-{}", item.id),
                            item.display_name.clone(),
                            item.description.clone(),
                            plugin_library_plugin_glyph(format!("plugin-glyph-{}", item.id), item, &item.display_name, k),
                            item.installed,
                            k,
                        )));
                    }
                    if columns == 2 && pair.len() == 1 {
                        line = line.child(el().key(format!("plugin-cell-spacer-{}", pair[0].id)).grow(1.0));
                    }
                    section = section.child(line);
                }
                body = body.child(section);
            }
        }
    } else {
        let visible: Vec<&state::SkillCatalogRow> = plugin_library_ranked(&s.skill_rows, &query, |row| vec![
            (row.name.as_str(), 0),
            (row.display_name.as_str(), 0),
            (row.short_description.as_str(), 200),
            (row.description.as_str(), 200),
            (row.path.as_str(), 400),
        ]);
        if visible.is_empty() {
            body = body.child(row().key("skills-empty-center").w_full().justify_center().child(
                el().key("skills-empty-width").w_full().max_w(672.0).child(plugin_library_empty("No skills found", "No skills match this search.", k)),
            ));
        } else {
            let mut section = col().key("skills-section").w_full();
            section = section.child(text("Skills").font(rune::TextStyle::new(15.0, 600.0)).color(k.c.text_base).px(12.0).pb(4.0).pt(8.0));
            let columns = if win_w < 640.0 { 1 } else { 2 };
            for pair in visible.chunks(columns) {
                let mut line = row().key(format!("skill-section-row-{}", pair[0].path)).w_full();
                for item in pair {
                    line = line.child(el().key(format!("skill-cell-{}", item.path)).grow(1.0).min_w(0.0).child(plugin_library_row(
                        format!("skill-row-{}", item.path),
                        item.display_name.clone(),
                        if item.short_description.is_empty() {
                            if item.description.is_empty() { "No description available".to_string() } else { item.description.clone() }
                        } else {
                            item.short_description.clone()
                        },
                        plugin_library_glyph(format!("skill-glyph-{}", item.path), &PLUGIN_LIBRARY_LIST_CHECKS, &item.display_name),
                        item.enabled,
                        k,
                    )));
                }
                if columns == 2 && pair.len() == 1 {
                    line = line.child(el().key(format!("skill-cell-spacer-{}", pair[0].path)).grow(1.0));
                }
                section = section.child(line);
            }
            body = body.child(section);
        }
    }

    let mut scroll = col().key("plugins-scroll")
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .child(hero)
        .child(search)
        .child(el().key("plugins-search-gap").h(24.0));
    if has_plugin_warnings {
        scroll = scroll.child(warnings);
    }
    scroll = scroll.child(body);

    col().key("plugins-surface")
        .grow(1.0)
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .child(header)
        .child(scroll)
        .into()
}

fn hubs_surface(dark: bool, k: &Kit) -> El {
    list_section_surface(
        "hubs",
        "Hubs",
        "New hub",
        "No hubs yet",
        &[],
        None,
        "No hubs yet",
        "Create one from the sidebar to coordinate work across repos.",
        None,
        None,
        false,
        dark,
        k,
    )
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
    // upstream: while the account is signed out the main pane is the Alto gate —
    // mascot, title with Beta badge, description, Sign in / View Alto plans.
    let gated = s.account_state == "signed-out";
    // upstream synbot: left sidebar (title + Beta badge, avatar tile, My bots section,
    // create row, title action) + main conversation column with the intro bubble.
    let sidebar = if gated {
        col().key("synbot-sidebar")
        .w(256.0)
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
                        text("Mates".to_string()).font(rune::TextStyle::new(20.0, 600.0)).color(k.c.text_base),
                    ),
                )
                .child(
                    el().key("synbot-beta")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(k.c.layer_02)
                        .child(text("Beta".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                ),
        )
        .child(
            text("Included with Synara Alto (Pro).".to_string())
                .font(type_::LABEL)
                .color(k.c.text_muted)
                .wrap(),
        )
    } else {
col().key("synbot-sidebar")
        .w(256.0)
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
                        text("Mates".to_string()).font(rune::TextStyle::new(20.0, 600.0)).color(k.c.text_base),
                    ),
                )
                .child(
                    el().key("synbot-beta")
                        .px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(k.c.layer_02)
                        .child(text("Beta".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted)),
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
                .child(text("SynMate".to_string()).font(type_::LABEL).color(k.c.text_base)),
        )
        .child(el().key("synbot-sb-gap1").h(6.0))
        .child(text("My mates".to_string()).font(type_::LABEL).color(k.c.text_muted))
        .child(
            text("No mates yet. Create one, or start with a ready-made team of mates.".to_string())
                .font(type_::LABEL)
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
                .child(text("Create a team of mates".to_string()).font(type_::LABEL).color(k.c.text_base)),
        )
        .child(el().key("synbot-sb-flex").grow(1.0))
    };

    let gate = col().key("synbot-gate")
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
                            text("Mates require Synara Alto (Pro)".to_string())
                                .font(rune::TextStyle::new(14.0, 500.0))
                                .color(k.c.text_base),
                        )
                        .child(
                            el().key("synbot-gate-beta")
                                .px(6.0)
                                .py(2.0)
                                .radius(5.0)
                                .fill(k.c.layer_02)
                                .child(text("Beta".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                        ),
                )
                .child(
                    text("Create coding mates that hand work to each other, run tasks in their own worktrees and report back to you. Included with Synara Alto (Pro).".to_string())
                        .font(rune::TextStyle::new(12.0, 400.0).lh(18.0))
                        .color(k.c.text_muted)
                        .w(380.0)
                        .wrap()
                        .align(rune::Align::Center),
                )
                .child(el().key("synbot-gate-gap2").h(18.0))
                .child(
                    row().key("synbot-gate-actions")
                        .gap(10.0)
                        .items_center()
                        .child(
                            el().key("synbot-gate-signin")
                                .role("button")
                                .label("Sign in".to_string())
                                .px(16.0)
                                .py(7.0)
                                .radius(16.0)
                                .fill(if s.ui_dark_theme() { crate::theme::c("#f5f5f5") } else { crate::theme::c("#1c1c1e") })
                                .child(
                                    text("Sign in".to_string())
                                        .font(rune::TextStyle::new(13.0, 500.0))
                                        .color(if s.ui_dark_theme() { crate::theme::c("#171717") } else { crate::theme::c("#f5f5f5") }),
                                ),
                        )
                        .child(
                            el().key("synbot-gate-plans")
                                .role("button")
                                .label("View Alto plans".to_string())
                                .px(16.0)
                                .py(7.0)
                                .radius(16.0)
                                .fill(if s.ui_dark_theme() { k.c.layer_02 } else { crate::theme::c("#eeeeee") })
                                .child(
                                    text("View Alto plans".to_string())
                                        .font(rune::TextStyle::new(13.0, 500.0))
                                        .color(k.c.text_base),
                                ),
                        ),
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
                                        .font(type_::MONO_CAPTION)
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
                                        .font(rune::TextStyle { size: 13.0, weight: 400.0, line_height: 20.0, ..rune::TextStyle::new(13.0, 400.0) })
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
                            text("Message SynMate".to_string()).font(type_::LABEL).color(k.c.text_faint),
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
        .child(sidebar)
        .child(main)
        .into()
}
fn translucent_sidebar_on(s: &ShellState) -> bool {
    s.settings_toggles
        .get("translucent-sidebar")
        .copied()
        .unwrap_or(true)
}

/// Wraps a sidebar/rail surface in native macOS vibrancy (`SystemMaterial::Sidebar`)
/// with a real translucent dark/light tint child layer so the vibrancy stays rich,
/// dark, and high-contrast (on macOS, `NSVisualEffectView` replaces the host's own
/// `.fill(...)`, so the tint must sit on a child overlay).
fn wrap_vibrant_sidebar(key: &str, w: f32, dark: bool, corners: [f32; 4], inner: El) -> El {
    let tint = if dark {
        crate::theme::c("#0a0b0b").alpha(0.86)
    } else {
        crate::theme::c("#ffffff").alpha(0.92)
    };
    el().key(key.to_string())
        .w(w)
        .h_full()
        .corners(corners)
        .system_material(rune::SystemMaterial::Sidebar)
        .child(
            el().key(format!("{key}-tint"))
                .w_full()
                .h_full()
                .corners(corners)
                .fill(tint)
                .child(inner),
        )
}

fn default_layout_toggles() -> std::collections::HashMap<String, bool> {
    // Local UI settings mirror the defaults in apps/web/src/appSettings.ts where
    // an upstream counterpart exists; a few rows are Rune-only and use the same
    // persistence path so they stop resetting on every launch.
    let mut m = std::collections::HashMap::new();
    for (k, v) in [
        ("translucent-sidebar", true),
        ("env-open-default", false),
        ("env-subagents", true),
        ("env-usage", true),
        ("env-repository", true),
        ("env-pull-request", true),
        ("env-editor", true),
        ("env-actions", true),
        ("env-recap", true),
        ("env-pinned-messages", true),
        ("env-project-instructions", false),
        ("env-notepad", false),
        ("topbar-thread-tabs", true),
        ("topbar-handoff", true),
        ("topbar-project-actions", true),
        ("chats-effort-slider", true),
        ("chats-effort-bars", true),
        ("chats-stream", true),
        ("chats-suggestions", true),
        ("chats-fold", true),
        ("chats-move-top", true),
        ("chats-confirm-archive", false),
        ("chats-confirm-delete", true),
        ("chats-confirm-terminal", true),
        ("chats-diff-wrap", false),
        ("chats-pr-colors", true),
        ("chats-fork-upstreams", false),
        ("notif-desktop", true),
        ("notif-toast", true),
        ("notif-subagents", true),
        ("archive-auto", false),
        ("usage-side-codex", true),
        ("usage-side-claude", true),
        ("usage-side-cursor", false),
        ("usage-side-antigravity", false),
        ("usage-side-grok", false),
        ("usage-side-droid", false),
        ("usage-side-opencode", false),
        ("usage-side-pi", false),
        ("usage-side-devin", false),
        ("usage-popovers", false),
        ("usage-details-default", false),
        ("usage-banked-resets", true),
        ("usage-credits-totals", true),
        ("usage-sidebar-bottom", false),
        ("usage-rate-warnings", true),
        ("layout-working-top", true),
        ("layout-sect-chats", true),
        ("layout-sect-hubs", true),
        ("layout-sect-automation", true),
        ("computer-preview", true),
        ("appsnap-sound", true),
        ("models-attribution", true),
        ("privacy-error-reports", false),
        ("privacy-usage-stats", false),
        ("wt-delete-on-archive", false),
        ("wt-shared-checkout", false),
        ("trail-sound", false),
        ("system-ui-font", false),
        ("font-smoothing", cfg!(target_os = "macos")),
    ] {
        m.insert(k.to_string(), v);
    }
    m
}

fn settings_toggle_persisted_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "translucent-sidebar" => "translucentSidebar",
        "env-open-default" => "environmentPanelDefaultOpen",
        "env-subagents" => "showEnvironmentSubagents",
        "env-usage" => "showEnvironmentUsage",
        "env-repository" => "showEnvironmentRepository",
        "env-pull-request" => "showEnvironmentPullRequest",
        "env-editor" => "showEnvironmentEditor",
        "env-actions" => "showEnvironmentActions",
        "env-recap" => "showEnvironmentRecap",
        "env-pinned-messages" => "showEnvironmentPinned",
        "env-project-instructions" => "showEnvironmentInstructions",
        "env-notepad" => "showEnvironmentNotepad",
        "topbar-thread-tabs" => "showOpenThreadTabs",
        "topbar-handoff" => "showHeaderHandoff",
        "topbar-project-actions" => "showHeaderActions",
        "chats-effort-slider" => "composerEffortSlider",
        "chats-effort-bars" => "composerEffortBars",
        "chats-stream" => "enableAssistantStreaming",
        "chats-suggestions" => "showComposerSuggestions",
        "chats-fold" => "collapseFinishedTurns",
        "chats-move-top" => "anchorSentMessagesToTop",
        "chats-confirm-archive" => "confirmThreadArchive",
        "chats-confirm-delete" => "confirmThreadDelete",
        "chats-confirm-terminal" => "confirmTerminalTabClose",
        "chats-diff-wrap" => "diffWordWrap",
        "chats-pr-colors" => "showPullRequestDiffColors",
        "chats-fork-upstreams" => "githubInboxIncludeUpstreams",
        "notif-desktop" => "enableSystemTaskCompletionNotifications",
        "notif-toast" => "enableTaskCompletionToasts",
        "notif-subagents" => "notifyAfterSubagentsFinish",
        "archive-auto" => "archiveCompletedThreads",
        "usage-side-codex" => "railUsageShowCodex",
        "usage-side-claude" => "railUsageShowClaude",
        "usage-side-cursor" => "railUsageShowCursor",
        "usage-side-antigravity" => "railUsageShowAntigravity",
        "usage-side-grok" => "railUsageShowGrok",
        "usage-side-droid" => "railUsageShowDroid",
        "usage-side-opencode" => "railUsageShowOpenCode",
        "usage-side-pi" => "railUsageShowPi",
        "usage-side-devin" => "railUsageShowDevin",
        "usage-popovers" => "usagePopoversEnabled",
        "usage-details-default" => "usageDetailsDefaultOpen",
        "usage-banked-resets" => "usagePopoverShowResetCredits",
        "usage-credits-totals" => "usagePopoverShowUsageLines",
        "usage-sidebar-bottom" => "usageSidebarBottom",
        "usage-rate-warnings" => "showRateLimitWarnings",
        "layout-working-top" => "sidebarThreadAttentionFirst",
        "layout-sect-chats" => "showChatsSection",
        "layout-sect-hubs" => "showGroupsSection",
        "layout-sect-automation" => "showAutomationRunThreads",
        "computer-preview" => "autoOpenComputerPane",
        "appsnap-sound" => "appSnapPlaySound",
        "models-attribution" => "gitAttributionEnabled",
        "privacy-error-reports" => "shareErrorReports",
        "privacy-usage-stats" => "shareUsageStatistics",
        "wt-delete-on-archive" => "archiveDeletesOrphanedWorktree",
        "wt-shared-checkout" => "useSharedLocalCheckout",
        "trail-sound" => "messageTrailSoundEnabled",
        "system-ui-font" => "systemUiFont",
        "font-smoothing" => "enableNativeFontSmoothing",
        _ => return None,
    })
}

fn read_settings_file_object() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(appearance_settings_path())
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn write_settings_file_object(object: serde_json::Map<String, serde_json::Value>) {
    let path = appearance_settings_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&serde_json::Value::Object(object)) {
        let _ = std::fs::write(path, format!("{text}\n"));
    }
}

fn read_new_chat_default_from_object(
    object: &serde_json::Map<String, serde_json::Value>,
) -> (String, String) {
    let provider = object
        .get("defaultProvider")
        .and_then(serde_json::Value::as_str)
        .filter(|provider| USER_PROVIDER_KINDS.contains(provider))
        .unwrap_or(DEFAULT_NEW_CHAT_PROVIDER)
        .to_string();
    let instance_id = object
        .get("defaultProviderInstanceId")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    (provider, instance_id)
}

fn insert_new_chat_default_into_object(
    object: &mut serde_json::Map<String, serde_json::Value>,
    provider: &str,
    instance_id: &str,
) {
    object.insert("defaultProvider".to_string(), serde_json::json!(provider));
    object.insert(
        "defaultProviderInstanceId".to_string(),
        serde_json::json!(instance_id),
    );
}

fn load_new_chat_default() -> (String, String) {
    read_new_chat_default_from_object(&read_settings_file_object())
}

fn save_new_chat_default(provider: &str, instance_id: &str) {
    let mut object = read_settings_file_object();
    insert_new_chat_default_into_object(&mut object, provider, instance_id);
    write_settings_file_object(object);
}

fn normalize_sticky_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "gemini" => Some("antigravity"),
        "kilo" => Some("opencode"),
        provider => USER_PROVIDER_KINDS
            .iter()
            .copied()
            .find(|candidate| *candidate == provider),
    }
}

fn read_sticky_model_selections_from_object(
    object: &serde_json::Map<String, serde_json::Value>,
) -> (
    std::collections::BTreeMap<String, state::StickyModelSelection>,
    String,
) {
    let mut selections = std::collections::BTreeMap::new();
    if let Some(map) = object
        .get("stickyModelSelectionByProvider")
        .and_then(serde_json::Value::as_object)
    {
        for (key, raw) in map {
            let Some(provider) = raw
                .get("provider")
                .and_then(serde_json::Value::as_str)
                .and_then(normalize_sticky_provider)
            else {
                continue;
            };
            let slug = raw
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let instance_id = raw
                .get("instanceId")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(key)
                .trim()
                .to_string();
            if slug.is_empty() || instance_id.is_empty() || instance_id != key.trim() {
                continue;
            }
            selections.insert(
                instance_id.clone(),
                state::StickyModelSelection {
                    provider: provider.to_string(),
                    instance_id,
                    slug,
                },
            );
        }
    }
    let active = object
        .get("stickyActiveProvider")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    (selections, active)
}

fn insert_sticky_model_selections_into_object(
    object: &mut serde_json::Map<String, serde_json::Value>,
    selections: &std::collections::BTreeMap<String, state::StickyModelSelection>,
    active_instance_id: &str,
) {
    if selections.is_empty() {
        object.remove("stickyModelSelectionByProvider");
        object.remove("stickyActiveProvider");
        return;
    }
    let mut persisted = serde_json::Map::new();
    for (key, selection) in selections {
        persisted.insert(
            key.clone(),
            serde_json::json!({
                "provider": selection.provider,
                "instanceId": selection.instance_id,
                "model": selection.slug,
            }),
        );
    }
    object.insert(
        "stickyModelSelectionByProvider".to_string(),
        serde_json::Value::Object(persisted),
    );
    object.insert(
        "stickyActiveProvider".to_string(),
        serde_json::json!(active_instance_id),
    );
}

fn load_sticky_model_selections() -> (
    std::collections::BTreeMap<String, state::StickyModelSelection>,
    String,
) {
    read_sticky_model_selections_from_object(&read_settings_file_object())
}

fn starred_effort_name(effort: usize) -> &'static str {
    match effort.min(4) {
        0 => "minimal",
        1 => "low",
        2 => "medium",
        3 => "high",
        _ => "max",
    }
}

fn starred_effort_index(value: &str) -> Option<usize> {
    match value.trim().to_lowercase().as_str() {
        "minimal" => Some(0),
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(3),
        "max" | "xhigh" | "ultra" => Some(4),
        _ => None,
    }
}

fn same_starred_preset(
    left: &state::StarredModelPreset,
    right: &state::StarredModelPreset,
) -> bool {
    left.provider == right.provider
        && left.instance_id == right.instance_id
        && left.slug == right.slug
        && left.effort == right.effort
        && left.fast_mode == right.fast_mode
}

fn read_starred_models_from_object(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Vec<state::StarredModelPreset> {
    let mut presets = Vec::new();
    let Some(rows) = object
        .get("starredModels")
        .and_then(serde_json::Value::as_array)
    else {
        return presets;
    };
    for raw in rows {
        let Some(provider) = raw
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .and_then(normalize_sticky_provider)
        else {
            continue;
        };
        let slug = raw
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if slug.is_empty() {
            continue;
        }
        let instance_id = raw
            .get("instanceId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(provider)
            .to_string();
        let effort = raw
            .get("effort")
            .and_then(serde_json::Value::as_str)
            .and_then(starred_effort_index);
        let fast_mode = raw.get("fastMode").and_then(serde_json::Value::as_bool);
        let preset = state::StarredModelPreset {
            provider: provider.to_string(),
            instance_id,
            slug,
            effort,
            fast_mode,
        };
        if !presets.iter().any(|existing| same_starred_preset(existing, &preset)) {
            presets.push(preset);
        }
    }
    presets
}

fn insert_starred_models_into_object(
    object: &mut serde_json::Map<String, serde_json::Value>,
    presets: &[state::StarredModelPreset],
) {
    if presets.is_empty() {
        object.remove("starredModels");
        return;
    }
    let rows = presets
        .iter()
        .map(|preset| {
            let mut row = serde_json::Map::new();
            row.insert("provider".into(), serde_json::json!(preset.provider));
            if preset.instance_id != preset.provider {
                row.insert("instanceId".into(), serde_json::json!(preset.instance_id));
            }
            row.insert("model".into(), serde_json::json!(preset.slug));
            row.insert(
                "effort".into(),
                preset
                    .effort
                    .map(|effort| serde_json::json!(starred_effort_name(effort)))
                    .unwrap_or(serde_json::Value::Null),
            );
            row.insert(
                "fastMode".into(),
                preset
                    .fast_mode
                    .map(serde_json::Value::Bool)
                    .unwrap_or(serde_json::Value::Null),
            );
            serde_json::Value::Object(row)
        })
        .collect();
    object.insert("starredModels".into(), serde_json::Value::Array(rows));
}

fn load_starred_models() -> Vec<state::StarredModelPreset> {
    read_starred_models_from_object(&read_settings_file_object())
}

fn save_starred_models(s: &ShellState) {
    let mut object = read_settings_file_object();
    insert_starred_models_into_object(&mut object, &s.starred);
    write_settings_file_object(object);
}

fn save_sticky_model_selections(s: &ShellState) {
    let mut object = read_settings_file_object();
    insert_sticky_model_selections_into_object(
        &mut object,
        &s.sticky_model_selections,
        &s.sticky_active_instance_id,
    );
    write_settings_file_object(object);
}

fn merge_settings_toggles_from_object(
    toggles: &mut std::collections::HashMap<String, bool>,
    object: &serde_json::Map<String, serde_json::Value>,
) {
    for key in toggles.clone().keys() {
        let Some(persisted_key) = settings_toggle_persisted_key(key) else {
            continue;
        };
        if let Some(value) = object.get(persisted_key).and_then(serde_json::Value::as_bool) {
            toggles.insert(key.clone(), value);
        }
    }
}

fn insert_settings_toggles_into_object(
    toggles: &std::collections::HashMap<String, bool>,
    object: &mut serde_json::Map<String, serde_json::Value>,
) {
    let mut entries = toggles.iter().collect::<Vec<_>>();
    entries.sort_by_key(|(key, _)| *key);
    for (key, value) in entries {
        if let Some(persisted_key) = settings_toggle_persisted_key(key) {
            object.insert(persisted_key.to_string(), serde_json::json!(value));
        }
    }
}

fn load_settings_toggles() -> std::collections::HashMap<String, bool> {
    let mut toggles = default_layout_toggles();
    let object = read_settings_file_object();
    merge_settings_toggles_from_object(&mut toggles, &object);
    toggles
}

fn save_settings_toggles(
    toggles: &std::collections::HashMap<String, bool>,
) {
    let mut object = read_settings_file_object();
    insert_settings_toggles_into_object(toggles, &mut object);
    write_settings_file_object(object);
}

fn toggle_setting_key(s: &mut ShellState, key: &str) {
    let current = s.settings_toggles.get(key).copied().unwrap_or(false);
    s.settings_toggles.insert(key.to_string(), !current);
    save_settings_toggles(&s.settings_toggles);
}

#[cfg(test)]
mod settings_toggle_persistence_tests {
    use super::*;

    #[test]
    fn upstream_backed_defaults_match_app_settings() {
        let defaults = default_layout_toggles();
        assert_eq!(defaults.get("chats-confirm-archive"), Some(&false));
        assert_eq!(defaults.get("chats-fold"), Some(&true));
        assert_eq!(defaults.get("env-open-default"), Some(&false));
        assert_eq!(defaults.get("env-project-instructions"), Some(&false));
        assert_eq!(defaults.get("chats-fork-upstreams"), Some(&false));
        assert_eq!(defaults.get("usage-side-codex"), Some(&true));
        assert_eq!(defaults.get("usage-side-claude"), Some(&true));
        assert_eq!(defaults.get("usage-side-cursor"), Some(&false));
        assert_eq!(defaults.get("usage-side-devin"), Some(&false));
        assert_eq!(defaults.get("usage-banked-resets"), Some(&true));
        assert_eq!(defaults.get("usage-credits-totals"), Some(&true));
        assert_eq!(defaults.get("usage-rate-warnings"), Some(&true));
        assert_eq!(defaults.get("layout-working-top"), Some(&true));
        assert_eq!(defaults.get("layout-sect-chats"), Some(&true));
        assert_eq!(defaults.get("layout-sect-hubs"), Some(&true));
        assert_eq!(defaults.get("layout-sect-automation"), Some(&true));
    }

    #[test]
    fn persisted_upstream_keys_override_defaults() {
        let mut object = serde_json::Map::new();
        object.insert("confirmThreadArchive".into(), serde_json::json!(true));
        object.insert("collapseFinishedTurns".into(), serde_json::json!(false));
        object.insert("environmentPanelDefaultOpen".into(), serde_json::json!(true));
        object.insert("railUsageShowCodex".into(), serde_json::json!(false));
        let mut toggles = default_layout_toggles();
        merge_settings_toggles_from_object(&mut toggles, &object);
        assert_eq!(toggles.get("chats-confirm-archive"), Some(&true));
        assert_eq!(toggles.get("chats-fold"), Some(&false));
        assert_eq!(toggles.get("env-open-default"), Some(&true));
        assert_eq!(toggles.get("usage-side-codex"), Some(&false));
        assert_eq!(toggles.get("usage-side-claude"), Some(&true));
        assert_eq!(toggles.get("chats-confirm-delete"), Some(&true));
    }

    #[test]
    fn writing_uses_upstream_keys_and_preserves_unrelated_settings() {
        let mut toggles = default_layout_toggles();
        toggles.insert("chats-confirm-archive".into(), true);
        toggles.insert("chats-fold".into(), false);
        let mut object = serde_json::Map::new();
        object.insert("uiDensity".into(), serde_json::json!("compact"));
        object.insert("unrelatedFutureSetting".into(), serde_json::json!({"keep": true}));
        insert_settings_toggles_into_object(&toggles, &mut object);
        assert_eq!(object.get("confirmThreadArchive").and_then(serde_json::Value::as_bool), Some(true));
        assert_eq!(object.get("collapseFinishedTurns").and_then(serde_json::Value::as_bool), Some(false));
        assert_eq!(object.get("uiDensity").and_then(serde_json::Value::as_str), Some("compact"));
        assert!(object.contains_key("unrelatedFutureSetting"));
        assert!(!object.contains_key("chats-confirm-archive"));
    }

    #[test]
    fn provider_switch_toggles_disabled_membership() {
        let mut disabled = Vec::new();
        toggle_provider_in_disabled_list(&mut disabled, "codex");
        assert_eq!(disabled, vec!["codex".to_string()]);
        toggle_provider_in_disabled_list(&mut disabled, "claudeAgent");
        assert_eq!(disabled, vec!["codex".to_string(), "claudeAgent".to_string()]);
        toggle_provider_in_disabled_list(&mut disabled, "codex");
        assert_eq!(disabled, vec!["claudeAgent".to_string()]);
    }

    #[test]
    fn restore_labels_notice_toggle_changes_and_reset_restores_defaults() {
        let mut s = state::ShellState::default();
        s.settings_toggles = default_layout_toggles();
        assert!(!settings_restore_changed_labels(&s).contains(&"Archive confirmation"));
        assert!(!settings_restore_changed_labels(&s).contains(&"Sidebar usage accounts"));
        s.settings_toggles.insert("chats-confirm-archive".into(), true);
        assert!(settings_restore_changed_labels(&s).contains(&"Archive confirmation"));
        s.settings_toggles.insert("usage-side-codex".into(), false);
        assert!(settings_restore_changed_labels(&s).contains(&"Sidebar usage accounts"));
        apply_default_settings_state(&mut s);
        assert_eq!(s.settings_toggles.get("chats-confirm-archive"), Some(&false));
        assert_eq!(s.settings_toggles.get("usage-side-codex"), Some(&true));
    }
}

fn setting_row_anchor_id(title: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch.to_ascii_lowercase());
        } else {
            pending_dash = true;
        }
    }
    format!("setting-{slug}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SettingsSearchEntry {
    section: &'static str,
    section_label: &'static str,
    title: &'static str,
    keywords: &'static str,
    description: &'static str,
    target: Option<&'static str>,
}

macro_rules! settings_entry {
    ($section:literal, $section_label:literal, $title:literal, $keywords:literal, $description:literal) => {
        SettingsSearchEntry {
            section: $section,
            section_label: $section_label,
            title: $title,
            keywords: $keywords,
            description: $description,
            target: None,
        }
    };
}

macro_rules! settings_targeted_entry {
    ($section:literal, $section_label:literal, $title:literal, $keywords:literal, $description:literal, $target:literal) => {
        SettingsSearchEntry {
            section: $section,
            section_label: $section_label,
            title: $title,
            keywords: $keywords,
            description: $description,
            target: Some($target),
        }
    };
}

fn settings_search_entries() -> &'static [SettingsSearchEntry] {
    &[
        settings_entry!("accounts", "Accounts", "Accounts", "agent sign ins profiles", "Agent sign-ins."),
        settings_entry!("accounts", "Accounts", "Add account", "sign in agent provider", "Add an agent account."),
        settings_entry!("general", "General", "Agent and account", "default provider agent codex account", "New chats start on this account until you pick another in the model picker."),
        settings_entry!("general", "General", "New threads", "default workspace mode draft threads local worktree", "Pick the default workspace mode for newly created draft threads."),
        settings_entry!("general", "General", "Keep computer awake", "caffeinate sleep prevent sleep power battery agent working", "Keep this computer awake while an agent is working."),
        settings_entry!("general", "General", "Time format", "clock 12 hour 24 hour system default", "System default follows your browser or OS clock preference."),
        settings_entry!("general", "General", "Welcome tour", "first run setup feature tour provider selection", "Replay the first-run setup."),
        settings_entry!("general", "General", "App tour", "activity tasks inbox code review tour", "See where Activity, Tasks, Inbox, and Code review live."),
        settings_entry!("appearance", "Appearance", "Theme", "dark light system color mode", "Choose the application color theme."),
        settings_entry!("appearance", "Appearance", "Empty chat background", "ascii background temple gradient off empty chat backdrop", "Choose the artwork behind an empty chat."),
        settings_entry!("appearance", "Appearance", "Backdrop intensity", "empty chat background opacity strength slider", "Control the strength of the empty-chat backdrop."),
        settings_entry!("appearance", "Appearance", "UI density", "compact comfortable spacious spacing sidebar composer chat gutters settings", "Control spacing in the sidebar, composer, chat gutters, and settings."),
        settings_entry!("appearance", "Appearance", "Chat width", "standard wide full chat column tables", "Control how wide the chat column grows."),
        settings_entry!("appearance", "Appearance", "Base font size", "font size app text ui chat", "Adjust the app text base in pixels."),
        settings_entry!("appearance", "Appearance", "Terminal font size", "terminal text size monospace", "Set the terminal font size."),
        settings_entry!("appearance", "Appearance", "Terminal font", "terminal monospace jetbrains mono font", "Choose the terminal font family."),
        settings_entry!("appearance", "Appearance", "Font smoothing", "antialiasing crisp text rendering", "Use lighter, crisper text rendering."),
        settings_entry!("layout", "Layout", "Working and unread on top", "recently active thread order sidebar", "Move working and unread threads above the rest."),
        settings_entry!("layout", "Layout", "Chats", "standalone chats list sidebar footer", "Show the standalone Chats list in the sidebar footer."),
        settings_entry!("layout", "Layout", "Hubs", "hubs tab sidebar switcher", "Show the Hubs tab in the sidebar switcher."),
        settings_entry!("layout", "Layout", "Automation runs", "automation runs threads sidebar", "Show the thread each standalone automation run creates."),
        settings_entry!("chats", "Chats", "Follow-up behavior", "queue steer active turn ctrl enter", "Choose whether messages sent during an active turn wait in the queue or steer the current run."),
        settings_entry!("chats", "Chats", "Side chat expiry", "expire side chat idle one hour 24 hours never", "Expire a side chat after it sits idle."),
        settings_entry!("chats", "Chats", "Max title words", "automatic thread title words rename", "Auto-generated thread titles use at most this many words."),
        settings_entry!("chats", "Chats", "Enter while dictating", "voice note recording transcribe send enter", "Choose what Enter does while a voice note is recording."),
        settings_entry!("chats", "Chats", "Assistant output", "token by token streaming output response", "Show token-by-token output while a response is in progress."),
        settings_entry!("chats", "Chats", "Fold finished turns", "hide finished turn tool calls intermediate messages worked for", "Hide a finished turn's tool calls and intermediate messages."),
        settings_entry!("chats", "Chats", "Move sent messages to top", "move sent message top conversation follow replies", "Move each sent message to the top of the conversation."),
        settings_entry!("chats", "Chats", "Show suggestions", "predicted next message composer suggestions tab", "Show a predicted next message in the empty composer."),
        settings_entry!("chats", "Chats", "Show effort slider in the composer", "reasoning effort slider fast mode model picker", "Show effort as a slider at the bottom of the composer's model picker."),
        settings_entry!("chats", "Chats", "Show effort bars in the composer", "reasoning effort bars model scroll click", "Show reasoning effort as bars next to the model."),
        settings_entry!("chats", "Chats", "Confirm thread archive", "ask before archiving thread safety confirmation", "Ask before archiving a thread."),
        settings_entry!("chats", "Chats", "Confirm thread deletion", "ask before deleting thread chat history safety confirmation", "Ask before deleting a thread and its chat history."),
        settings_entry!("chats", "Chats", "Confirm terminal tab close", "ask before closing terminal tab clearing history safety confirmation", "Ask before closing a terminal tab and clearing its history."),
        settings_entry!("notifications", "Notifications", "Activity toasts", "in app toast chat managed terminal agent finishes needs input", "Show an in-app toast when a chat or managed terminal agent finishes or needs input."),
        settings_entry!("notifications", "Notifications", "Desktop notifications", "os notification background terminal agent finish input", "Show an OS notification when a chat or managed terminal agent finishes or needs input."),
        settings_entry!("notifications", "Notifications", "Wait for subagents", "background subagents finished alert", "Alert once the agent and all of its background subagents have finished."),
        settings_entry!("notifications", "Notifications", "AppSnap capture sound", "sound shutter appsnap capture", "Play a sound when an AppSnap is captured."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "Keyboard shortcuts", "key bindings hotkeys advanced keybindings", "Review keyboard shortcuts."),
        settings_targeted_entry!("shortcuts", "Keyboard shortcuts", "Keybindings", "shortcuts keybindings json file advanced bindings preferred editor", "Open the persisted `keybindings.json` file to edit advanced bindings directly.", "setting-keybindings"),
        settings_entry!("shortcuts", "Keyboard shortcuts", "Toggle sidebar", "ctrl b collapse reveal sidebar", "Collapse or reveal the sidebar shell."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "Add project", "ctrl shift o open folder project", "Open the Create project dialog to import a local folder."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "Search projects and threads", "ctrl k command palette search chats projects", "Open the sidebar search palette from anywhere in the app."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "New thread", "ctrl n fresh thread project", "Start a fresh thread in the current project."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "New terminal thread", "ctrl shift t terminal mode", "Create a thread that opens directly into terminal mode."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "Close tab", "ctrl w close current thread tab", "Close the current thread tab."),
        settings_entry!("shortcuts", "Keyboard shortcuts", "Change model", "ctrl shift m composer model picker", "Open the composer model picker."),
        settings_entry!("providers", "Providers", "Providers", "coding agents codex claude cursor opencode devin", "Enable and manage coding agents."),
        settings_entry!("providers", "Providers", "Codex", "openai codex cli agent provider", "Configure Codex."),
        settings_entry!("providers", "Providers", "Claude", "anthropic claude code cli agent provider", "Configure Claude."),
        settings_entry!("providers", "Providers", "OpenCode", "opencode cli agent provider", "Configure OpenCode."),
        settings_entry!("providers", "Providers", "Command Code", "command code cli agent provider", "Configure Command Code."),
        settings_entry!("models", "Models", "Add Synara attribution", "created with synara pull requests commits attribution", "Add Synara attribution to pull requests and commits."),
        settings_entry!("usage", "Usage", "Usage popovers", "usage summary provider composer model picker", "Show a usage summary when opening a provider or the composer model picker."),
        settings_entry!("usage", "Usage", "Show details by default", "usage details default popovers", "Show usage details by default in usage popovers."),
        settings_entry!("usage", "Usage", "Show banked resets", "banked resets usage quota", "Show banked resets in usage popovers."),
        settings_entry!("usage", "Usage", "Show credits and token totals", "credits token totals quota usage", "Show credits and token totals in usage popovers."),
        settings_entry!("usage", "Usage", "Show usage at the bottom of the sidebar", "sidebar bottom quota usage", "Show usage at the bottom of the sidebar."),
        settings_entry!("usage", "Usage", "Rate limit warnings", "provider close to rate limit warning", "Warn when a provider reports that you are close to a rate limit."),
        settings_entry!("computer", "Computer use", "Live preview", "desktop control computer preview agent acts", "Show the live preview the first time an agent acts on the desktop."),
        settings_entry!("appsnap", "AppSnap", "Capture sound", "shutter sound appsnap capture", "Play a sound when an AppSnap is captured."),
        settings_entry!("worktrees", "Worktrees", "Delete worktree on archive", "archive undo clean worktree delete task stopped", "Remove a clean worktree only if the task has stopped."),
        settings_entry!("worktrees", "Worktrees", "Use the shared local checkout", "share dependencies build outputs worktrees project", "Share dependencies and build outputs across worktrees of the same project."),
        settings_entry!("archive", "Archive", "Archive completed threads", "automatically archive threads completed idle week", "Automatically archive threads when their task completes and they have been idle for a week."),
        settings_entry!("privacy", "Privacy", "Share error reports", "anonymous crash error reports diagnostics", "Send anonymized crash and error reports to help fix bugs."),
        settings_entry!("privacy", "Privacy", "Share usage statistics", "anonymous product usage statistics analytics", "Send anonymized product usage statistics."),
    ]
}

fn settings_search_entry_target(entry: &SettingsSearchEntry) -> String {
    entry
        .target
        .map(str::to_string)
        .unwrap_or_else(|| setting_row_anchor_id(entry.title))
}

fn settings_search_entry_is_visible(s: &ShellState, entry: &SettingsSearchEntry) -> bool {
    // Provider-scoped optional rows disappear with the provider upstream, so
    // search must not deep-link to a row that is not rendered.
    !(entry.section == "usage"
        && entry.title == "Show banked resets"
        && !provider_enabled(s, "codex"))
}

fn ranked_settings_search_entries(query: &str) -> Vec<&'static SettingsSearchEntry> {
    let normalized = plugin_library_normalize_text(query);
    if normalized.is_empty() {
        return Vec::new();
    }
    plugin_library_ranked(settings_search_entries(), &normalized, |entry| {
        vec![
            (entry.title, 0),
            (entry.keywords, 200),
            (entry.description, 200),
            (entry.section_label, 400),
        ]
    })
    .into_iter()
    .take(12)
    .collect()
}

fn select_settings_section(s: &mut ShellState, section: &str) {
    s.settings_section = section.to_string();
    s.settings_search_input = rune::TextEdit::default();
    if s.settings_section == "alto" {
        crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
    } else if s.settings_section == "usage" {
        crate::commands::send(crate::commands::ShellCommand::FetchProviderUsage);
    }
}

fn open_settings_surface(s: &mut ShellState) {
    let already_open = s.surface == "settings";
    s.account_popover_open = false;
    s.surface = "settings".into();
    s.settings_section = "general".into();
    if !already_open {
        s.settings_search_input = rune::TextEdit::default();
    }
}

fn is_settings_menu_accelerator(ev: &rune::KeyEvent) -> bool {
    ev.is_command(',') && !ev.mods.shift && !ev.mods.alt
}

fn select_settings_search_result(s: &mut ShellState, tx: &mut rune::Tx, entry: &SettingsSearchEntry) {
    select_settings_section(s, entry.section);
    tx.scroll_key_to(settings_search_entry_target(entry), 96.0);
}

fn settings_section_icon(section: &str) -> &'static rune::Icon {
    match section {
        "profile" => &crate::central_icons::CI_USER,
        "accounts" => &crate::central_icons::CI_PEOPLE_ID_CARD,
        "alto" | "privacy" => &crate::central_icons::CI_SHIELD,
        "appearance" => &crate::central_icons::CI_COLOR_PALETTE,
        "layout" => &crate::central_icons::CI_LAYOUT_SIDEBAR,
        "chats" => &crate::central_icons::CI_CHAT_BUBBLES,
        "notifications" => &crate::central_icons::CI_BELL,
        "shortcuts" => &crate::central_icons::CI_KEYBOARD,
        "providers" => &crate::central_icons::CI_PUZZLE,
        "models" => &crate::central_icons::CI_BRAIN,
        "skills" => &crate::central_icons::CI_BUILDING_BLOCKS,
        "usage" => &crate::central_icons::CI_GAUGE,
        "synbot" => &crate::central_icons::CI_ROBOT,
        "connectors" => &crate::central_icons::CI_CONNECTORS_1,
        "integrations" => &crate::central_icons::CI_PLUGIN_1,
        "devices" => &crate::central_icons::CI_GLOBE,
        "computer" => &crate::central_icons::CI_COMPUTER_USE,
        "appsnap" => &crate::central_icons::CI_SCREEN_CAPTURE,
        "worktrees" => &crate::central_icons::CI_BRANCH_SIMPLE,
        "archive" => &crate::central_icons::CI_ARCHIVE,
        "advanced" => &crate::central_icons::CI_TOOLBOX,
        "about" => &crate::central_icons::CI_CIRCLE_INFO,
        _ => &crate::central_icons::CI_SETTINGS_GEAR_4,
    }
}

fn settings_surface(s: &ShellState, k: &Kit) -> El {
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    // upstream settings: full-screen surface with its own nav sidebar (pinned
    // group then titled groups) and a centered content column per section.
    // upstream settingsNavigation.ts verbatim: group order, item order, icons, beta badges.
    let groups: &[(&str, &[(&str, &str, &str, &'static rune::Icon, bool)])] = &[
        ("", &[
            ("profile", "Profile", "Your stats.", &crate::central_icons::CI_USER, false),
            ("accounts", "Accounts", "Agent sign-ins.", &crate::central_icons::CI_PEOPLE_ID_CARD, false),
            ("alto", "Synara Alto (Pro)", "Remote, Design, and Pro plan.", &crate::central_icons::CI_SHIELD, false),
        ]),
        ("Synara", &[
            ("general", "General", "Defaults for new chats, power, time, and getting started.", &crate::central_icons::CI_SETTINGS_GEAR_4, false),
            ("appearance", "Appearance", "Customize the theme, typography, density, and time format.", &crate::central_icons::CI_COLOR_PALETTE, false),
            ("layout", "Layout", "Sidebar and panels.", &crate::central_icons::CI_LAYOUT_SIDEBAR, false),
            ("chats", "Chats", "Interaction rules.", &crate::central_icons::CI_CHAT_BUBBLES, false),
            ("notifications", "Notifications", "Alerts.", &crate::central_icons::CI_BELL, false),
            ("shortcuts", "Keyboard shortcuts", "Key bindings.", &crate::central_icons::CI_KEYBOARD, false),
        ]),
        ("Agents", &[
            ("providers", "Providers", "Coding agents.", &crate::central_icons::CI_PUZZLE, false),
            ("models", "Models", "Model configuration.", &crate::central_icons::CI_BRAIN, false),
            ("skills", "Skills", "Reusable workflows.", &crate::central_icons::CI_BUILDING_BLOCKS, false),
            ("usage", "Usage", "See remaining", &crate::central_icons::CI_GAUGE, false),
            ("synbot", "Mates", "Choose how mates recap their work, control chats, prove merges and share the load.", &crate::central_icons::CI_ROBOT, true),
        ]),
        ("Connections", &[
            ("connectors", "Connectors", "Remote MCP servers.", &crate::central_icons::CI_CONNECTORS_1, false),
            ("integrations", "External agents", "Scoped local agent access.", &crate::central_icons::CI_PLUGIN_1, false),
            ("devices", "Devices", "Computers connected to this workspace.", &crate::central_icons::CI_GLOBE, false),
            ("computer", "Computer use", "Desktop control.", &crate::central_icons::CI_COMPUTER_USE, true),
            ("appsnap", "AppSnap", "Screen capture.", &crate::central_icons::CI_SCREEN_CAPTURE, false),
        ]),
        ("Workspace", &[
            ("worktrees", "Worktrees", "Workspace management.", &crate::central_icons::CI_BRANCH_SIMPLE, false),
            ("archive", "Archive", "Thread management.", &crate::central_icons::CI_ARCHIVE, false),
        ]),
        ("System", &[
            ("privacy", "Privacy", "Sharing and access.", &crate::central_icons::CI_SHIELD, false),
            ("advanced", "Advanced", "System tools.", &crate::central_icons::CI_TOOLBOX, false),
            ("about", "About", "Version and releases.", &crate::central_icons::CI_CIRCLE_INFO, false),
        ]),
    ];
    let settings_nav_bg = crate::theme::c(if s.ui_dark_theme() { "#151515" } else { "#ffffff" });
    let mut nav = col().key("settings-nav")
        .w(220.0)
        .h_full()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .px(10.0)
        .py(12.0)
        .gap(2.0);
    if !translucent_sidebar_on(s) {
        nav = nav.fill(settings_nav_bg);
    }
    nav = nav
        .child(
            el().key("settings-title")
                .w_full()
                .px(8.0)
                .pb(6.0)
                .child(
                    text("Settings").font(rune::TextStyle::new(20.0, 700.0)).color(k.c.text_base),
                ),
        )
        .child(
            el().key("settings-search")
                .w_full()
                .px(8.0)
                .py(4.0)
                .radius(9999.0)
                .fill(k.c.layer_01)
                .border(1.0, if s.settings_search_input.focused { k.c.border_focus } else { k.c.border_base })
                .child(
                    row().key("settings-search-row")
                        .w_full()
                        .gap(6.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 11.0).color(k.c.text_faint))
                        .child(
                            rune::text_input(&s.settings_search_input, type_::LABEL)
                                .key("settings-search-input")
                                .label("Search settings")
                                .placeholder("Search settings\u{2026}", k.c.text_faint)
                                .grow(1.0)
                                .color(k.c.text_base)
                                .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                .on_edit(|s: &mut ShellState| &mut s.settings_search_input),
                        ),
                ),
        )
        .child(el().key("settings-nav-gap").h(8.0));
    let settings_query = s.settings_search_input.text.trim();
    let settings_results = ranked_settings_search_entries(settings_query)
        .into_iter()
        .filter(|entry| settings_search_entry_is_visible(s, entry))
        .collect::<Vec<_>>();
    if !settings_query.is_empty() {
        if settings_results.is_empty() {
            nav = nav.child(
                text("No matching settings".to_string())
                    .font(type_::UI_XS)
                    .color(k.c.text_faint),
            );
        }
        for (index, entry) in settings_results.iter().copied().enumerate() {
            let select_section = move |s: &mut ShellState, tx: &mut rune::Tx| {
                select_settings_search_result(s, tx, entry);
            };
            let select_section_title = move |s: &mut ShellState, tx: &mut rune::Tx| {
                select_settings_search_result(s, tx, entry);
            };
            nav = nav.child(
                col().key(format!("settings-search-result-{index}"))
                    .w_full()
                    .child(
                        row().key(format!("settings-search-section-{index}"))
                            .role("button")
                            .label(entry.section_label)
                            .w_full()
                            .h(28.0 * density_scale)
                            .px(8.0)
                            .radius(6.0)
                            .gap(8.0 * density_scale)
                            .items_center()
                            .hover_fill(k.c.layer_01)
                            .child(rune::icon(settings_section_icon(entry.section), 14.0).color(k.c.text_muted))
                            .child(text(entry.section_label.to_string()).font(type_::LABEL).color(k.c.text_muted))
                            .on_press_tx(select_section),
                    )
                    .child(
                        row().key(format!("settings-search-title-{index}"))
                            .role("button")
                            .label(entry.title)
                            .w_full()
                            .h(24.0 * density_scale)
                            .pl(30.0)
                            .pr(8.0)
                            .radius(6.0)
                            .items_center()
                            .hover_fill(k.c.layer_01)
                            .child(text(entry.title.to_string()).font(type_::LABEL).color(k.c.text_base).truncate())
                            .on_press_tx(select_section_title),
                    ),
            );
        }
    } else {
        for (group_label, items) in groups {
            if !group_label.is_empty() {
                nav = nav
                    .child(el().key(format!("sg-{group_label}-gap")).h(10.0))
                    .child(
                        text(group_label.to_string())
                            .font(type_::SECTION)
                            .color(k.c.text_faint),
                    )
                    .child(el().key(format!("sg-{group_label}-gap2")).h(2.0));
            }
            for (id, label, _desc, icon, beta) in *items {
                let idstr = id.to_string();
                let active = s.settings_section == *id;
                let mut rowel = el().key(format!("settings-nav-{id}"))
                    .role("button")
                    .label(*label)
                    .w_full()
                    .h(28.0 * density_scale)
                    .px(8.0)
                    .radius(6.0)
                    .child(
                        row().key(format!("settings-navrow-{id}"))
                            .w_full()
                            .gap(8.0 * density_scale)
                            .items_center()
                            .child(rune::icon(*icon, 14.0).color(if active { k.c.text_base } else { k.c.text_muted }))
                            .child(
                                text(label.to_string())
                                    .font(type_::LABEL)
                                    .color(if active { k.c.text_base } else { k.c.text_muted }),
                            )
                            .child(el().key(format!("settings-navsp-{id}")).grow(1.0))
                            .child(if *beta {
                                el().key(format!("settings-beta-{id}"))
                                    .px(4.0)
                                    .py(1.0)
                                    .radius(4.0)
                                    .fill(k.c.layer_02)
                                    .child(text("Beta".to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint))
                            } else {
                                el().key(format!("settings-beta-none-{id}"))
                            }),
                    );
                if active {
                    rowel = rowel.fill(k.c.layer_02);
                }
                nav = nav.child(rowel.on_press(move |s: &mut ShellState| {
                    s.settings_section = idstr.clone();
                    if idstr == "alto" {
                        crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                    } else if idstr == "usage" {
                        crate::commands::send(crate::commands::ShellCommand::FetchProviderUsage);
                    }
                }));
            }
        }
    }
    // content column: find active item metadata
    let mut title = "General";
    let mut desc = "";
    for (_, items) in groups {
        for (id, label, d, _icon, _beta) in *items {
            if s.settings_section == *id {
                title = label;
                desc = d;
            }
        }
    }
    let nav = if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("settings-nav-vibrant", 220.0, s.ui_dark_theme(), [0.0; 4], nav)
    } else {
        nav
    };
    let shortcuts_section = s.settings_section == "shortcuts";
    let header_action_label = if shortcuts_section {
        "Reset all to defaults"
    } else {
        "Restore defaults"
    };
    let header_action_disabled = if shortcuts_section {
        !shortcut_any_customized(s)
    } else {
        settings_restore_changed_labels(s).is_empty()
    };
    col().key("settings")
        .grow(1.0)
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(if translucent_sidebar_on(s) { rune::Color::TRANSPARENT } else { k.c.bg_base })
        .child(
            row().key("settings-row")
                .grow(1.0)
                .min_h(0.0)
                .w_full()
                .child(nav)
                .child(
                    col().key("settings-content-scroll")
                        .grow(1.0)
                        .min_h(0.0)
                        .h_full()
                        .scroll(rune::ScrollSpec::default())
                        .fill(k.c.bg_base)
                        .items_center()
                        .child(
                            col().key("settings-content")
                                .w(676.0)
                                .px(24.0)
                                .pt(38.0)
                                .pb(24.0)
                                .gap(8.0)
                                .child(
                                    row().key("settings-eyebrow")
                                        .w_full()
                                        .pb(6.0)
                                        .gap(5.0)
                                        .items_center()
                                        .child(text("Settings for").font(type_::MONO_CAPTION).color(k.c.text_muted))
                                        .child(text("This computer").font(type_::MONO_CAPTION).color(k.c.text_base)),
                                )
                                .child(
                                    row().key("settings-title-row")
                                        .w_full()
                                        .items_center()
                                        .child(
                                            text(title.to_string())
                                                .font(rune::TextStyle::new(22.0, 500.0))
                                                .color(k.c.text_base),
                                        )
                                        .child(el().key("settings-title-spacer").grow(1.0))
                                        .child({
                                            el().key("settings-restore")
                                                .role("button")
                                                .label(header_action_label.to_string())
                                                .px(10.0)
                                                .py(4.0)
                                                .radius(6.0)
                                                .border(1.0, k.c.border_base)
                                                .opacity(if header_action_disabled { 0.45 } else { 1.0 })
                                                .disabled(header_action_disabled)
                                                .on_press(|s: &mut ShellState| {
                                                    if s.settings_section == "shortcuts" {
                                                        if shortcut_any_customized(s) {
                                                            s.shortcut_reset_all_confirm = true;
                                                            s.shortcut_reset_focus_pending = true;
                                                        }
                                                    } else if !settings_restore_changed_labels(s).is_empty() {
                                                        s.settings_restore_confirm = true;
                                                        s.settings_restore_focus_pending = true;
                                                    }
                                                })
                                                .child(
                                                    row().key("settings-restore-row")
                                                        .gap(5.0)
                                                        .items_center()
                                                        .child(rune::icon(&rune_theme_opencode::icons::RESET, 10.0).color(k.c.text_muted))
                                                        .child(text(header_action_label.to_string()).font(type_::LABEL).color(k.c.text_base)),
                                                )
                                                .into()
                                        }),
                                )
                                .child(
                                    text(desc.to_string())
                                        .font(type_::LABEL)
                                        .color(k.c.text_muted),
                                )
                                .child(el().key("settings-gap").h(22.0))
                                .child(if s.settings_section == "alto" {
                                    settings_alto_body(s, k)
                                } else if s.settings_section == "archive" {
                                    settings_archive_panel(s, k)
                                } else {
                                    settings_body(&s.settings_section, k, &s.providers_failed, &s.models, &s.settings_toggles, s.appearance_density, s.appearance_chat_width, s.appearance_bg_style, s.appearance_bg_intensity, s.ui_dark_theme(), &s.theme_mode, &s.provider_rows, &s.browser_engine, s.plugins_installed_count + s.skills_enabled_count, s)
                                }),
                        ),
                ),
        )
        .into()
}

fn archive_button(key: String, label: String, destructive: bool, k: &Kit) -> El {
    el().key(key)
        .role("button")
        .label(label.clone())
        .px(9.0)
        .py(4.0)
        .radius(7.0)
        .border(1.0, if destructive { crate::theme::c("#7c2d2d") } else { k.c.border_base })
        .fill(if destructive { crate::theme::c("#3a1717") } else { k.c.layer_02 })
        .child(
            text(label)
                .font(type_::LABEL)
                .color(if destructive { crate::theme::c("#f0a6a6") } else { k.c.text_base }),
        )
        .into()
}

fn archived_subtree_delete_order(threads: &[state::ThreadRow], root: &str) -> Vec<String> {
    fn visit(threads: &[state::ThreadRow], id: &str, out: &mut Vec<String>) {
        let mut children: Vec<&state::ThreadRow> = threads
            .iter()
            .filter(|t| t.parent_thread_id == id)
            .collect();
        children.sort_by(|a, b| a.id.cmp(&b.id));
        for child in children.into_iter().rev() {
            visit(threads, &child.id, out);
        }
        out.push(id.to_string());
    }
    let mut out = Vec::new();
    visit(threads, root, &mut out);
    out
}

fn settings_archive_panel(s: &ShellState, k: &Kit) -> El {
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    let archived_ids: std::collections::HashSet<&str> = s
        .threads
        .iter()
        .filter(|t| !t.archived_at.is_empty())
        .map(|t| t.id.as_str())
        .collect();
    let mut archived: Vec<&state::ThreadRow> = s
        .threads
        .iter()
        .filter(|t| {
            !t.archived_at.is_empty()
                && t.deleted_at.is_empty()
                && t.sidechat_source_thread_id.is_empty()
                && (t.parent_thread_id.is_empty() || !archived_ids.contains(t.parent_thread_id.as_str()))
        })
        .collect();
    archived.sort_by(|a, b| {
        let a_key = if !a.archived_at.is_empty() { a.archived_at.as_str() } else if !a.updated_at.is_empty() { a.updated_at.as_str() } else { a.created_at.as_str() };
        let b_key = if !b.archived_at.is_empty() { b.archived_at.as_str() } else if !b.updated_at.is_empty() { b.updated_at.as_str() } else { b.created_at.as_str() };
        b_key.cmp(a_key).then_with(|| b.id.cmp(&a.id))
    });

    let mut out = col().key("sb-archive").gap(4.0);
    if archived.is_empty() {
        return out
            .child(
                col().key("sb-archive-empty")
                    .w_full()
                    .py(28.0)
                    .items_center()
                    .gap(6.0)
                    .child(
                        el().key("sb-archive-icon")
                            .w(36.0).h(36.0).center()
                            .radius(18.0)
                            .border(1.0, k.c.border_base)
                            .child(rune::icon(&rune_theme_opencode::icons::TRASH, 14.0).color(k.c.text_muted)),
                    )
                    .child(text("No archived threads".to_string()).font(type_::LABEL).color(k.c.text_base))
                    .child(text("Archived threads will appear here and can be restored to the sidebar.".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted).w(360.0).wrap()),
            )
            .child(set_subhead("Automatic archiving", k))
            .child(set_card("sb-archive-auto", k, density_scale, vec![
                set_tog("archive-auto", "Archive completed threads", "Automatically archive threads when their task completes and they have been idle for a week.", k, &s.settings_toggles),
            ]))
            .into();
    }

    let query = s.archive_search_input.text.trim().to_ascii_lowercase();
    let visible: Vec<&state::ThreadRow> = archived
        .iter()
        .copied()
        .filter(|t| {
            if query.is_empty() {
                return true;
            }
            let project_name = s
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map(|p| p.name.as_str())
                .unwrap_or("Unknown project");
            t.title.to_ascii_lowercase().contains(&query)
                || project_name.to_ascii_lowercase().contains(&query)
        })
        .collect();

    out = out.child(
        row().key("sb-archive-search-row")
            .w_full()
            .h(32.0)
            .px(10.0)
            .gap(7.0)
            .items_center()
            .radius(9.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 12.0).color(k.c.text_faint))
            .child(
                rune::text_input(&s.archive_search_input, type_::LABEL)
                    .key("archive-search")
                    .label("Search archived threads")
                    .placeholder("Search archived threads", k.c.text_faint)
                    .grow(1.0)
                    .on_edit(|s: &mut ShellState| &mut s.archive_search_input),
            ),
    );
    let count_label = if query.is_empty() {
        format!("{} archived thread{}", archived.len(), if archived.len() == 1 { "" } else { "s" })
    } else {
        format!("{} of {} archived threads", visible.len(), archived.len())
    };
    let confirming_all = s.archive_delete_confirm.as_deref() == Some("*");
    let delete_all_ids: Vec<String> = visible
        .iter()
        .flat_map(|t| archived_subtree_delete_order(&s.threads, &t.id))
        .collect();
    out = out.child(
        row().key("sb-archive-count-row")
            .w_full()
            .px(2.0)
            .py(4.0)
            .items_center()
            .child(text(count_label).font(type_::MONO_CAPTION).color(k.c.text_muted))
            .child(el().key("sb-archive-count-spacer").grow(1.0))
            .child(if query.is_empty() {
                archive_button(
                    "sb-archive-delete-all".into(),
                    if confirming_all { "Confirm delete all".into() } else { "Delete all".into() },
                    true,
                    k,
                )
                .on_press(move |s: &mut ShellState| {
                    if s.archive_delete_confirm.as_deref() == Some("*") {
                        for tid in &delete_all_ids {
                            crate::commands::send(crate::commands::ShellCommand::DeleteThread(tid.clone()));
                        }
                        s.archive_delete_confirm = None;
                    } else {
                        s.archive_delete_confirm = Some("*".into());
                    }
                })
            } else {
                el().key("sb-archive-delete-all-hidden").h(0.0).into()
            }),
    );

    if visible.is_empty() {
        out = out.child(
            col().key("sb-archive-no-match")
                .w_full()
                .py(24.0)
                .center()
                .child(
                    text(format!("No archived threads match “{}”.", s.archive_search_input.text.trim()))
                        .font(type_::LABEL)
                        .color(k.c.text_muted),
                ),
        );
    }

    let mut project_ids: Vec<String> = s.projects.iter().map(|p| p.id.clone()).collect();
    if visible.iter().any(|t| !project_ids.iter().any(|id| id == &t.project_id)) {
        project_ids.push(String::new());
    }
    for project_id in project_ids {
        let rows: Vec<&state::ThreadRow> = visible
            .iter()
            .copied()
            .filter(|t| t.project_id == project_id || (project_id.is_empty() && !s.projects.iter().any(|p| p.id == t.project_id)))
            .collect();
        if rows.is_empty() {
            continue;
        }
        let project_name = s
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Unknown project".to_string());
        out = out.child(set_subhead(&project_name, k));
        let mut cards: Vec<El> = Vec::new();
        for t in rows {
            let tid_restore = t.id.clone();
            let tid_delete = t.id.clone();
            let confirming = s.archive_delete_confirm.as_deref() == Some(t.id.as_str());
            let stamp = if !t.archived_at.is_empty() { t.archived_at.as_str() } else { t.created_at.as_str() };
            let delete_label = if confirming { "Confirm delete" } else { "Delete" };
            cards.push(
                row().key(format!("archive-thread-{}", t.id))
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(
                        col().key(format!("archive-thread-copy-{}", t.id))
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(text(t.title.clone()).font(type_::LABEL).color(k.c.text_base).truncate())
                            .child(
                                text(format!("Archived {}", crate::commands::relative_time_pub(stamp)))
                                    .font(type_::MONO_CAPTION)
                                    .color(k.c.text_muted),
                            ),
                    )
                    .child(
                        archive_button(format!("archive-restore-{}", t.id), "Restore".into(), false, k)
                            .on_press(move |_s: &mut ShellState| {
                                crate::commands::send(crate::commands::ShellCommand::UnarchiveThread(tid_restore.clone()));
                            }),
                    )
                    .child(
                        archive_button(format!("archive-delete-{}", t.id), delete_label.into(), true, k)
                            .on_press(move |s: &mut ShellState| {
                                if s.archive_delete_confirm.as_deref() == Some(tid_delete.as_str()) {
                                    for subtree_tid in archived_subtree_delete_order(&s.threads, &tid_delete) {
                                        crate::commands::send(crate::commands::ShellCommand::DeleteThread(subtree_tid));
                                    }
                                    s.archive_delete_confirm = None;
                                } else {
                                    s.archive_delete_confirm = Some(tid_delete.clone());
                                }
                            }),
                    )
                    .into(),
            );
        }
        out = out.child(set_card(&format!("sb-archive-list-{project_id}"), k, density_scale, cards));
    }

    out.child(set_subhead("Automatic archiving", k))
        .child(set_card("sb-archive-auto", k, density_scale, vec![
            set_tog("archive-auto", "Archive completed threads", "Automatically archive threads when their task completes and they have been idle for a week.", k, &s.settings_toggles),
        ]))
        .into()
}

fn set_card(key: &str, k: &Kit, density_scale: f32, children: Vec<El>) -> El {
    // Electron SETTINGS_CARD_CLASS_NAME + SETTINGS_STACKED_ROWS_DIVIDER_CLASS_NAME:
    // rounded-xl (12px), 1px border, soft fill, and 1px hairline dividers between rows.
    let mut c = col().key(key.to_string())
        .w_full()
        .mb(16.0)
        .radius(12.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);
    for (idx, ch) in children.into_iter().enumerate() {
        if idx > 0 {
            c = c.child(
                el().key(format!("{key}-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(k.c.border_base),
            );
        }
        c = c.child(
            el().key(format!("{key}-row-{idx}"))
                .w_full()
                .px(14.0)
                .py(10.0 * density_scale)
                .child(ch),
        );
    }
    c.into()
}

fn set_subhead(label: &str, k: &Kit) -> El {
    // Electron SETTINGS_SECTION_LABEL_CLASS_NAME: px-2 py-1 text-ui-xs muted.
    el().key(format!("ssub-{label}")).px(8.0).pt(10.0).pb(4.0).child(
        text(label.to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted),
    ).into()
}


fn set_tog_slim(key: &'static str, label: &str, icon_key: &str, k: &Kit, toggles: &std::collections::HashMap<String, bool>) -> El {
    let on = toggles.get(key).copied().unwrap_or(false);
    let mut r = row().key(setting_row_anchor_id(label))
        .w_full()
        .py(5.0)
        .gap(8.0)
        .items_center();
    if let Some(ic) = crate::provider_icons::named(icon_key) {
        r = r.child(rune::icon(ic, 13.0).color(k.c.text_muted));
    }
    r.child(
            el().key(format!("sts-{key}-l")).grow(1.0).child(
                text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
            ),
        )
        .child(
            rune_kit::Switch::new(on).hide_label()
                .on_toggle(move |s: &mut ShellState| {
                    toggle_setting_key(s, key);
                })
                .build(k),
        )
        .into()
}

fn set_tog(key: &'static str, label: &str, caption: &str, k: &Kit, toggles: &std::collections::HashMap<String, bool>) -> El {
    let on = toggles.get(key).copied().unwrap_or(false);
    col().key(setting_row_anchor_id(label))
        .w_full()
        .py(6.0)
        .gap(4.0)
        .child(
            row().key(format!("st-{key}-row"))
                .w_full()
                .items_center()
                .child(el().key(format!("st-{key}-l")).grow(1.0).child(
                    text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                ))
                .child(
                    rune_kit::Switch::new(on).hide_label()
                        .on_toggle(move |s: &mut ShellState| {
                            toggle_setting_key(s, key);
                        })
                        .build(k),
                ),
        )
        .child(text(caption.to_string()).w(480.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted))
        .into()
}

fn encode_when_text(when_ast: Option<&serde_json::Value>) -> Option<String> {
    let when_ast = when_ast?;
    match keybindingrules_rs::port::encode_keybinding_when(when_ast.clone()) {
        Ok(serde_json::Value::String(text)) if !text.is_empty() => Some(text),
        _ => None,
    }
}

fn shortcut_assessment(
    s: &ShellState,
    recorder: &crate::state::ShortcutRecorderState,
) -> crate::keybindings::RecorderAssessment {
    let Some(shortcut) = recorder.recorded.as_ref() else {
        return crate::keybindings::RecorderAssessment::default();
    };
    // Once a save starts the dialog keeps judging against the bindings it
    // started from, exactly like the upstream frozen view: the edit itself
    // changes the live source underneath it.
    let keybindings = recorder
        .frozen_keybindings
        .as_ref()
        .unwrap_or(&s.keybindings);
    let default_keybindings = recorder
        .frozen_default_keybindings
        .as_ref()
        .unwrap_or(&s.default_keybindings);
    if recorder.numbered {
        crate::keybindings::evaluate_numbered_recorder_shortcut(
            keybindings,
            default_keybindings,
            shortcut,
            &recorder.commands,
            recorder.when_ast.as_ref(),
            &recorder.replacing_rules,
        )
    } else {
        crate::keybindings::evaluate_recorder_shortcut(
            keybindings,
            default_keybindings,
            shortcut,
            &recorder.command,
            recorder.when_ast.as_ref(),
            recorder.replacing_rule.as_ref(),
        )
    }
}

fn same_live_resolved_rule(rule: &serde_json::Value, bindings: &[serde_json::Value]) -> bool {
    let Some(identity) = crate::keybindings::resolved_rule_identity(rule) else {
        return false;
    };
    bindings.iter().any(|candidate| {
        crate::keybindings::resolved_rule_identity(candidate).as_deref() == Some(identity.as_str())
    })
}

/// Whether the row/binding that opened the recorder still exists in the live
/// editor model. Saving is deliberately unfrozen: external edits must not be
/// overwritten from a stale snapshot.
fn shortcut_recorder_stale(
    s: &ShellState,
    recorder: &crate::state::ShortcutRecorderState,
) -> bool {
    if recorder.frozen_keybindings.is_some() {
        return false;
    }
    if recorder.numbered {
        let commands = recorder
            .commands
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        // Exploding a numbered family removes the grouped row that opened the
        // dialog, even when every member command still exists.
        return crate::keybindings::numbered_family_rule_groups(&s.keybindings, &commands).is_none();
    }
    if let Some(replacing) = recorder.replacing_rule.as_ref() {
        return !same_live_resolved_rule(replacing, &s.keybindings);
    }
    false
}

fn freeze_shortcut_recorder_for_save(s: &mut ShellState) {
    if let Some(recorder) = &mut s.shortcut_recorder {
        if recorder.frozen_keybindings.is_none() {
            recorder.frozen_keybindings = Some(s.keybindings.clone());
            recorder.frozen_default_keybindings = Some(s.default_keybindings.clone());
        }
        recorder.saving = true;
        recorder.error.clear();
    }
}

fn submit_shortcut_recorder(s: &mut ShellState) -> bool {
    let Some(recorder) = s.shortcut_recorder.clone() else {
        return false;
    };
    let Some(shortcut) = recorder.recorded.clone() else {
        return false;
    };
    let assessment = shortcut_assessment(s, &recorder);
    if !assessment.ready() || recorder.unsupported_key || shortcut_recorder_stale(s, &recorder) {
        return false;
    }

    let mut candidates = Vec::new();
    if recorder.numbered {
        for (index, command) in recorder.commands.iter().enumerate() {
            let mut member_shortcut = shortcut.clone();
            if let Some(object) = member_shortcut.as_object_mut() {
                object.insert("key".into(), serde_json::json!((index + 1).to_string()));
            }
            let Some(key) = crate::keybindings::keybinding_value_from_shortcut(&member_shortcut) else {
                if let Some(recorder) = &mut s.shortcut_recorder {
                    recorder.error = "That key cannot be saved as a shortcut.".into();
                }
                return true;
            };
            candidates.push((command.clone(), key, recorder.replacing_rules.get(index).cloned()));
        }
    } else {
        let Some(key) = crate::keybindings::keybinding_value_from_shortcut(&shortcut) else {
            if let Some(recorder) = &mut s.shortcut_recorder {
                recorder.error = "That key cannot be saved as a shortcut.".into();
            }
            return true;
        };
        candidates.push((recorder.command.clone(), key, recorder.replacing_rule.clone()));
    }

    let mut edits = Vec::new();
    for conflict in assessment.conflicts {
        if let Some(encoded) = crate::keybindings::encode_keybinding_rule(&conflict) {
            edits.push(serde_json::json!({ "type": "remove", "rule": encoded }));
        }
    }
    for (command, key, replacing_rule) in candidates {
        let mut rule = serde_json::json!({
            "command": command,
            "key": key,
        });
        if let Some(when) = encode_when_text(recorder.when_ast.as_ref()) {
            rule.as_object_mut().map(|object| object.insert("when".into(), serde_json::json!(when)));
        }
        let mut set = serde_json::json!({ "type": "set", "rule": rule });
        if let Some(replacing) = replacing_rule.as_ref().and_then(crate::keybindings::encode_keybinding_rule) {
            set.as_object_mut().map(|object| object.insert("replacing".into(), replacing));
        }
        edits.push(set);
    }
    freeze_shortcut_recorder_for_save(s);
    crate::commands::send(crate::commands::ShellCommand::EditKeybindings(edits));
    true
}

fn shortcut_commands_customized(s: &ShellState, commands: &[String]) -> bool {
    commands.iter().any(|command| {
        !crate::keybindings::command_matches_defaults(
            &s.keybindings,
            &s.default_keybindings,
            command,
        )
    })
}

fn shortcut_reset_takeovers_for_commands(
    s: &ShellState,
    commands: &[String],
) -> Vec<serde_json::Value> {
    let mut takeovers = Vec::new();
    for command in commands {
        for rule in crate::keybindings::reset_takeover_rules(
            &s.keybindings,
            &s.default_keybindings,
            command,
        ) {
            if !takeovers.iter().any(|existing| {
                crate::keybindings::resolved_rule_identity(existing)
                    == crate::keybindings::resolved_rule_identity(&rule)
            }) {
                takeovers.push(rule);
            }
        }
    }
    takeovers
}

fn shortcut_rule_when(rule: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    rule.and_then(|rule| rule.get("whenAst").cloned())
        .filter(|when| !when.is_null())
}

fn open_shortcut_recorder_with_when(
    s: &mut ShellState,
    command: &str,
    label: &str,
    caption: &str,
    replacing_rule: Option<serde_json::Value>,
    inherited_when: Option<serde_json::Value>,
) {
    // Upstream `defaultWhenFor`: prefer the command's shipped scope so moved
    // shortcuts keep yielding to focused surfaces, then fall back to the
    // command's existing customized scope.
    let fallback_when = crate::keybindings::visible_rules_for_command(&s.default_keybindings, command)
        .first()
        .copied()
        .or_else(|| crate::keybindings::visible_rules_for_command(&s.keybindings, command).first().copied());
    let when_ast = shortcut_rule_when(replacing_rule.as_ref())
        .or(inherited_when)
        .or_else(|| shortcut_rule_when(fallback_when));
    s.shortcut_reset_all_confirm = false;
    s.shortcut_reset_focus_pending = false;
    let initial_recorded = replacing_rule
        .as_ref()
        .and_then(|rule| rule.get("shortcut"))
        .cloned();
    let replacing_rules = replacing_rule.clone().into_iter().collect();
    s.shortcut_recorder = Some(crate::state::ShortcutRecorderState {
        command: command.to_string(),
        commands: vec![command.to_string()],
        numbered: false,
        label: label.to_string(),
        caption: caption.to_string(),
        replacing_rule,
        replacing_rules,
        when_ast,
        recorded: initial_recorded,
        error: String::new(),
        saving: false,
        reset_confirm: false,
        held_modifiers: rune::Mods::default(),
        captured_since_modifiers: false,
        typed_character: None,
        unsupported_key: false,
        pressed_until: None,
        focus_pending: true,
        frozen_keybindings: None,
        frozen_default_keybindings: None,
    });
}

fn open_numbered_shortcut_recorder_with_when(
    s: &mut ShellState,
    commands: Vec<String>,
    label: &str,
    caption: &str,
    replacing_rules: Vec<serde_json::Value>,
    inherited_when: Option<serde_json::Value>,
) {
    let lead_command = commands.first().cloned().unwrap_or_default();
    let lead_replacing = replacing_rules.first().cloned();
    let fallback_when = crate::keybindings::visible_rules_for_command(&s.default_keybindings, &lead_command)
        .first()
        .copied()
        .or_else(|| crate::keybindings::visible_rules_for_command(&s.keybindings, &lead_command).first().copied());
    let when_ast = shortcut_rule_when(lead_replacing.as_ref())
        .or(inherited_when)
        .or_else(|| shortcut_rule_when(fallback_when));
    s.shortcut_reset_all_confirm = false;
    s.shortcut_reset_focus_pending = false;
    let initial_recorded = lead_replacing
        .as_ref()
        .and_then(|rule| rule.get("shortcut"))
        .cloned();
    s.shortcut_recorder = Some(crate::state::ShortcutRecorderState {
        command: lead_command,
        commands,
        numbered: true,
        label: label.to_string(),
        caption: caption.to_string(),
        replacing_rule: lead_replacing,
        replacing_rules,
        when_ast,
        recorded: initial_recorded,
        error: String::new(),
        saving: false,
        reset_confirm: false,
        held_modifiers: rune::Mods::default(),
        captured_since_modifiers: false,
        typed_character: None,
        unsupported_key: false,
        pressed_until: None,
        focus_pending: true,
        frozen_keybindings: None,
        frozen_default_keybindings: None,
    });
}

fn open_shortcut_recorder(
    s: &mut ShellState,
    command: &str,
    label: &str,
    caption: &str,
    replacing_rule: Option<serde_json::Value>,
) {
    open_shortcut_recorder_with_when(s, command, label, caption, replacing_rule, None);
}

fn remove_shortcut_rules(rules: &[serde_json::Value]) {
    let edits: Vec<serde_json::Value> = rules
        .iter()
        .filter_map(crate::keybindings::encode_keybinding_rule)
        .map(|encoded| serde_json::json!({ "type": "remove", "rule": encoded }))
        .collect();
    if !edits.is_empty() {
        crate::commands::send(crate::commands::ShellCommand::EditKeybindings(edits));
    }
}

fn set_row_shortcut(
    label: &str,
    caption: &str,
    row_key: &str,
    commands: Vec<String>,
    numbered: bool,
    bindings: Vec<(String, Vec<serde_json::Value>)>,
    k: &Kit,
) -> El {
    // Upstream keyboard-shortcuts row: bold label + caption, one keycap per
    // binding, then edit/add/remove controls. In the Electron UI add is a
    // hover-only plus on the last binding; Rune keeps it visible for native
    // discoverability while preserving the same actions.
    let mut keys_col = col().key(format!("skc-{row_key}-bindings"))
        .gap(4.0);
    if bindings.is_empty() {
        let commands_open = commands.clone();
        let command_open = commands.first().cloned().unwrap_or_default();
        let label_open = label.to_string();
        let caption_open = caption.to_string();
        keys_col = keys_col.child(
            row().key(format!("skc-{row_key}-unassigned"))
                .gap(6.0)
                .items_center()
                .child(
                    row().key(format!("skc-{row_key}-empty-cap"))
                        .px(10.0)
                        .py(4.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_01)
                        .child(text("Unassigned".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                )
                .child(
                    el().key(format!("skc-{row_key}-assign"))
                        .role("button")
                        .label(format!("Set shortcut for {label}"))
                        .w(22.0).h(22.0).center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PENCIL_LINE, 11.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            if numbered {
                                open_numbered_shortcut_recorder_with_when(
                                    s,
                                    commands_open.clone(),
                                    &label_open,
                                    &caption_open,
                                    Vec::new(),
                                    None,
                                );
                            } else {
                                open_shortcut_recorder(s, &command_open, &label_open, &caption_open, None);
                            }
                        }),
                ),
        );
    } else {
        let binding_count = bindings.len();
        for (index, (keys, rules)) in bindings.into_iter().enumerate() {
            let edit_commands = commands.clone();
            let edit_command = commands.first().cloned().unwrap_or_default();
            let edit_label = label.to_string();
            let edit_caption = caption.to_string();
            let edit_rules = rules.clone();
            let remove_rules = rules.clone();
            let mut binding_row = row().key(format!("skc-{row_key}-{index}"))
                .gap(5.0)
                .items_center()
                .child(
                    row().key(format!("skc-{row_key}-{index}-cap"))
                        .px(10.0)
                        .py(4.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_01)
                        .child(text(keys).font(type_::MONO_CAPTION).color(k.c.text_base)),
                )
                .child(
                    el().key(format!("skc-{row_key}-{index}-edit"))
                        .role("button")
                        .label(format!("Edit shortcut for {label}"))
                        .w(22.0).h(22.0).center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PENCIL_LINE, 11.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            if numbered {
                                open_numbered_shortcut_recorder_with_when(
                                    s,
                                    edit_commands.clone(),
                                    &edit_label,
                                    &edit_caption,
                                    edit_rules.clone(),
                                    None,
                                );
                            } else {
                                open_shortcut_recorder(
                                    s,
                                    &edit_command,
                                    &edit_label,
                                    &edit_caption,
                                    edit_rules.first().cloned(),
                                );
                            }
                        }),
                );
            if index + 1 == binding_count {
                let add_commands = commands.clone();
                let add_command = commands.first().cloned().unwrap_or_default();
                let add_label = label.to_string();
                let add_caption = caption.to_string();
                let add_rules = rules.clone();
                binding_row = binding_row.child(
                    el().key(format!("skc-{row_key}-{index}-add"))
                        .role("button")
                        .label(format!("Add shortcut for {label}"))
                        .w(22.0).h(22.0).center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::PLUS, 11.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            // Adding inherits this binding's `when` scope without replacing it,
                            // matching the upstream plus action.
                            let inherited_when = shortcut_rule_when(add_rules.first());
                            if numbered {
                                open_numbered_shortcut_recorder_with_when(
                                    s,
                                    add_commands.clone(),
                                    &add_label,
                                    &add_caption,
                                    Vec::new(),
                                    inherited_when,
                                );
                            } else {
                                open_shortcut_recorder_with_when(
                                    s,
                                    &add_command,
                                    &add_label,
                                    &add_caption,
                                    None,
                                    inherited_when,
                                );
                            }
                        }),
                );
            }
            binding_row = binding_row.child(
                el().key(format!("skc-{row_key}-{index}-remove"))
                    .role("button")
                    .label(format!("Remove shortcut for {label}"))
                    .w(22.0).h(22.0).center()
                    .radius(6.0)
                    .child(rune::icon(&rune_theme_opencode::icons::TRASH, 11.0).color(k.c.text_muted))
                    .on_press(move |_s: &mut ShellState| {
                        remove_shortcut_rules(&remove_rules);
                    }),
            );
            keys_col = keys_col.child(binding_row);
        }
    }

    row().key(setting_row_anchor_id(label))
        .w_full()
        .py(8.0)
        .gap(12.0)
        .items_center()
        .child(
            col().key(format!("skc-{row_key}-l"))
                .grow(1.0)
                .gap(2.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .child(text(caption.to_string()).w(420.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted)),
        )
        .child(keys_col)
        .into()
}

fn display_fs_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
    }
}

fn keybindings_file_row(s: &ShellState, k: &Kit) -> El {
    let resolving = s.keybindings_config_path.is_empty();
    let path_label = if resolving {
        "Resolving keybindings path...".to_string()
    } else {
        display_fs_path(&s.keybindings_config_path)
    };
    let control_label = if s.keybindings_file_opening { "Opening..." } else { "Open file" };
    let disabled = resolving || s.keybindings_file_opening;
    let target = s.keybindings_config_path.clone();
    let (status, status_color) = if s.keybindings_file_error.is_empty() {
        ("Opens in your preferred editor.".to_string(), k.c.text_muted)
    } else {
        (s.keybindings_file_error.clone(), crate::theme::c("#dc2626"))
    };
    row().key("setting-keybindings")
        .w_full()
        .gap(16.0)
        .items_center()
        .child(
            col().key("setting-keybindings-copy")
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text("Keybindings".to_string()).font(type_::LABEL).color(k.c.text_base))
                .child(
                    text("Open the persisted `keybindings.json` file to edit advanced bindings directly.".to_string())
                        .w(420.0)
                        .wrap()
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_muted),
                )
                .child(
                    text(path_label)
                        .w(420.0)
                        .wrap()
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_base),
                )
                .child(
                    text(status)
                        .w(420.0)
                        .wrap()
                        .font(type_::MONO_CAPTION)
                        .color(status_color),
                ),
        )
        .child(
            row().key("keybindings-open-file")
                .role("button")
                .label(control_label)
                .h(30.0)
                .px(12.0)
                .radius(8.0)
                .items_center()
                .fill(k.c.bg_base)
                .border(1.0, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .opacity(if disabled { 0.45 } else { 1.0 })
                .disabled(disabled)
                .child(text(control_label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.keybindings_file_opening = true;
                    s.keybindings_file_error.clear();
                    crate::commands::send(crate::commands::ShellCommand::OpenKeybindingsFile(target.clone()));
                }),
        )
        .into()
}

fn default_new_chat_account_row(s: &ShellState, k: &Kit) -> El {
    let label = "Agent and account";
    let caption = "New chats start on this account until you pick another in the model picker. After that they reuse your most recent choice.";
    let options = new_chat_account_options(s);
    let selected = selected_new_chat_account(s);
    let dirty = s.default_provider != DEFAULT_NEW_CHAT_PROVIDER
        || !s.default_provider_instance_id.is_empty();
    let mut title = row().key("default-account-title-row")
        .gap(4.0)
        .items_center()
        .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base));
    if dirty {
        title = title.child(
            el().key("default-account-reset")
                .role("button")
                .label("Reset agent and account to default")
                .size(20.0, 20.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(rune::icon(&rune_theme_opencode::icons::RESET, 10.0).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    reset_default_new_chat_account(s);
                    s.default_account_menu_open = false;
                }),
        );
    }

    let value_label = selected
        .as_ref()
        .map(|account| new_chat_account_label(account, &options))
        .unwrap_or_else(|| "Choose an enabled account".to_string());
    let selected_icon = selected
        .as_ref()
        .and_then(|account| {
            let icon_key = match account.provider.as_str() {
                "claudeAgent" => "claude",
                other => other,
            };
            crate::provider_icons::named(icon_key)
        });
    let disabled = options.is_empty();
    let trigger = row().key("default-account-select")
        .role("button")
        .label("Agent and account")
        .w(176.0)
        .h(30.0)
        .px(12.0)
        .gap(8.0)
        .radius(8.0)
        .items_center()
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_base)
        .hover_fill(k.c.layer_02)
        .opacity(if disabled { 0.45 } else { 1.0 })
        .child(if let Some(icon) = selected_icon {
            rune::icon(icon, 14.0).color(k.c.text_muted).into()
        } else {
            el().key("default-account-no-provider-icon").w(0.0).into()
        })
        .child(
            el().key("default-account-value-wrap")
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(value_label)
                        .font(type_::LABEL)
                        .color(if selected.is_some() { k.c.text_base } else { k.c.text_muted })
                        .truncate(),
                ),
        )
        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(k.c.text_muted));
    let trigger = if disabled {
        trigger
    } else {
        trigger.on_press(|s: &mut ShellState| {
            s.default_account_menu_open = !s.default_account_menu_open;
        })
    };

    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(16.0)
        .items_center()
        .child(
            col().key("default-account-left")
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(title)
                .child(text(caption.to_string()).w(420.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted)),
        )
        .child(trigger)
        .into()
}

fn set_row_control(label: &str, caption: &str, control: &str, k: &Kit) -> El {
    // Electron SettingsRow + SettingsSelectControl / Button outline:
    // h-8 (30px) px-3 (12px) rounded-lg (8px) border-border bg-background.
    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(16.0)
        .items_center()
        .child(
            col().key(format!("src-{label}-l"))
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .child(text(caption.to_string()).w(420.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted)),
        )
        .child(
            row().key(format!("src-{label}-c"))
                .h(30.0)
                .px(12.0)
                .radius(8.0)
                .items_center()
                .fill(k.c.bg_base)
                .border(1.0, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .child(text(control.to_string()).font(type_::LABEL).color(k.c.text_base)),
        )
        .into()
}

fn set_row_action(label: &str, caption: &str, control: &str, k: &Kit, action: fn(&mut ShellState)) -> El {
    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(16.0)
        .items_center()
        .child(
            col().key(format!("src-{label}-l"))
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .child(text(caption.to_string()).w(420.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted)),
        )
        .child(
            row().key(format!("src-{label}-c"))
                .role("button")
                .label(control)
                .h(30.0)
                .px(12.0)
                .radius(8.0)
                .items_center()
                .fill(k.c.bg_base)
                .border(1.0, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .child(text(control.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(action),
        )
        .into()
}

fn set_row_segmented(label: &str, caption: &str, options: &[&str], active: usize, k: &Kit) -> El {
    set_row_segmented_with_status(label, caption, None, options, active, k)
}

fn set_row_segmented_with_status(
    label: &str,
    caption: &str,
    status: Option<&str>,
    options: &[&str],
    active: usize,
    k: &Kit,
) -> El {
    // Electron SettingsSegmentedControl (SettingControls.tsx):
    // inline-flex items-center gap-1 of borderless size="sm" (h-7 px-2.5 rounded-lg)
    // buttons — active is variant="secondary" filled pill, inactive is variant="ghost".
    let mut seg = row().key(format!("srs-{label}-c")).gap(4.0).items_center();
    for (i, opt) in options.iter().enumerate() {
        let on = i == active;
        seg = seg.child(
            el().key(format!("srs-{label}-{opt}"))
                .h(28.0)
                .px(10.0)
                .radius(8.0)
                .center()
                .fill(if on { k.c.layer_02 } else { rune::Color::TRANSPARENT })
                .hover_fill(k.c.layer_02)
                .child(
                    text(opt.to_string())
                        .font(type_::LABEL)
                        .color(if on { k.c.text_base } else { k.c.text_muted }),
                ),
        );
    }
    let mut left = col().key(format!("srs-{label}-l"))
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
        .child(text(caption.to_string()).w(380.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted));
    if let Some(st) = status {
        left = left.child(
            el().key(format!("srs-{label}-status")).pt(2.0).child(
                text(st.to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        );
    }
    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(16.0)
        .items_center()
        .child(left)
        .child(seg)
        .into()
}


fn conn_item(idx: usize, name: &str, desc: &str, k: &Kit) -> El {
    // upstream: rounded-square brand badge with the simple-icons glyph in the
    // brand color (near-black marks inherit text color) + bold name + muted
    // one-line description + a plus button; unlisted brands fall back to a monogram.
    let key = name.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>();
    let badge_inner: El = match crate::brand_icons::named(&key) {
        Some((ic, hex)) => {
            let color = if crate::brand_icons::readable(hex) {
                crate::theme::c(hex)
            } else {
                k.c.text_base
            };
            rune::icon(ic, 15.0).color(color).into()
        }
        None => text(name.chars().next().unwrap_or('?').to_string())
            .font(type_::LABEL)
            .color(k.c.text_base)
            .into(),
    };
    row().key(format!("conn-item-{idx}"))
        .w(338.0)
        .py(7.0)
        .px(6.0)
        .gap(10.0)
        .items_center()
        .child(
            el().key(format!("conn-badge-{idx}"))
                .w(30.0).h(30.0).radius(8.0)
                .fill(k.c.layer_02)
                .border(1.0, k.c.border_base)
                .center()
                .child(badge_inner),
        )
        .child(
            col().key(format!("conn-text-{idx}"))
                .w(250.0)
                .gap(1.0)
                .child(
                    text(name.to_string())
                        .font(type_::LABEL)
                        .color(k.c.text_base),
                )
                .child(
                    text(desc.to_string())
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_muted)
                        .w(250.0)
                        .wrap(),
                ),
        )
        .child(el().key(format!("conn-sp-{idx}")).grow(1.0))
        .child(
            rune::icon(&rune_theme_opencode::icons::PLUS, 12.0)
                .color(k.c.text_muted),
        )
        .into()
}

fn connectors_grid(k: &Kit) -> El {
    // verbatim upstream catalog (packages/shared/src/mcpConnectors.ts)
    let catalog: [(&str, &str); 18] = [
        ("Supabase", "Query Postgres, manage projects, and deploy Edge Functions."),
        ("Vercel", "Manage projects and deployments, and read deployment logs."),
        ("WorkOS", "Manage users, organizations, SSO, and AuthKit in your dashboard."),
        ("Convex", "Start Convex apps and get setup and scaling guidance."),
        ("Cloudflare", "Build with Workers, KV, R2, and D1 on your account."),
        ("Slack", "Search, read, and post in your workspace. Needs your own Slack app."),
        ("Linear", "Find, create, and update issues, projects, and comments."),
        ("Notion", "Search, read, and edit pages and databases."),
        ("Sentry", "Investigate errors, issues, and releases."),
        ("Stripe", "Work with customers, payments, and Stripe docs."),
        ("Neon", "Manage serverless Postgres projects and branches."),
        ("Atlassian", "Work with Jira issues and Confluence pages."),
        ("Todoist", "Find, add, and complete tasks and projects."),
        ("PostHog", "Query product analytics, feature flags, and errors."),
        ("Netlify", "Create, deploy, and manage Netlify sites."),
        ("Railway", "Deploy and manage Railway projects and services."),
        ("Prisma", "Manage Prisma Postgres databases and backups."),
        ("Hugging Face", "Search models, datasets, Spaces, and papers."),
    ];
    let mut grid = col().key("conn-grid").gap(2.0);
    let mut i = 0;
    while i < catalog.len() {
        let mut r = row().key(format!("conn-row-{i}")).gap(8.0);
        r = r.child(conn_item(i, catalog[i].0, catalog[i].1, k));
        if i + 1 < catalog.len() {
            r = r.child(conn_item(i + 1, catalog[i + 1].0, catalog[i + 1].1, k));
        }
        grid = grid.child(r);
        i += 2;
    }
    grid.into()
}



fn settings_body(section: &str, k: &Kit, s_providers_failed: &[String], s_models: &[crate::state::ModelOption], toggles: &std::collections::HashMap<String, bool>, s_appearance_density: usize, s_appearance_chat_width: usize, s_appearance_bg_style: usize, s_appearance_bg_intensity: u8, s_dark_theme: bool, s_theme_mode: &str, s_provider_rows: &[crate::state::ProviderRow], _s_browser_engine: &str, s_installed_plugins_len: usize, s: &ShellState) -> El {
    let density_scale = crate::type_scale::ui_density_scale(s_appearance_density);
    // per-section content: rows rendered in upstream's label-left/control-right shape.
    match section {
        "appearance" => {
            let card = |key: &str, children: Vec<El>| -> El {
                let mut c = col().key(key.to_string())
                    .w_full()
                    .mb(14.0)
                    .px(18.0)
                    .py(14.0)
                    .gap(6.0)
                    .radius(12.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base);
                for ch in children {
                    c = c.child(ch);
                }
                c.into()
            };
            let subhead = |label: &str| -> El {
                text(label.to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted).into()
            };
            let title_with_reset = |key: &str, label: &str, visible: bool, group: &str| -> El {
                let base = el().key(format!("{key}-reset"))
                    .size(20.0, 20.0);
                let reset = if visible {
                    let action = group.to_string();
                    base.role("button")
                        .label(format!("Reset {label} to default"))
                        .radius(6.0)
                        .center()
                        .hover_fill(k.c.layer_02)
                        .child(rune::icon(&rune_theme_opencode::icons::RESET, 10.0).color(k.c.text_muted))
                        .on_press(move |s: &mut ShellState| {
                            match action.as_str() {
                                "density" => s.appearance_density = 1,
                                "chatwidth" => s.appearance_chat_width = 0,
                                "bgstyle" => s.appearance_bg_style = 0,
                                "bgintensity" => s.appearance_bg_intensity = 100,
                                "termfontsize" => {
                                    s.terminal_font_size_px = crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE;
                                    s.terminal_font_size_input = TextEdit::new(
                                        crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE.to_string(),
                                    );
                                }
                                "termfont" => {
                                    s.terminal_font_family_input = TextEdit::new("");
                                }
                                _ => {}
                            }
                            save_appearance_settings(s);
                            if matches!(action.as_str(), "termfontsize" | "termfont") {
                                apply_terminal_font_metrics(s);
                            }
                        })
                } else {
                    base
                };
                row().key(format!("{key}-title-row"))
                    .gap(6.0)
                    .items_center()
                    .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                    .child(reset)
                    .into()
            };
            let seg = |key: &str, label: &str, caption: &str, options: &[&str], sel: usize, group: &str, default_sel: usize| -> El {
                let mut btns = row().key(format!("{key}-seg")).gap(4.0);
                for (i, o) in options.iter().enumerate() {
                    let active = i == sel;
                    let kk = k.clone();
                    let g = group.to_string();
                    btns = btns.child(
                        row().key(format!("{key}-seg-{i}"))
                            .px(10.0)
                            .py(4.0)
                            .radius(9999.0)
                            .border(1.0, if active { k.c.bg_accent } else { k.c.border_base })
                            .fill(if active { k.c.surface_weak } else { k.c.layer_01 })
                            .child(text(o.to_string()).font(type_::LABEL).color(if active { k.c.text_accent } else { k.c.text_muted }))
                            .on_press(move |s: &mut ShellState| {
                                match g.as_str() {
                                    "density" => s.appearance_density = i,
                                    "chatwidth" => s.appearance_chat_width = i,
                                    "bgstyle" => s.appearance_bg_style = i,
                                    _ => {}
                                }
                                save_appearance_settings(s);
                            }),
                    );
                    let _ = kk;
                }
                col().key(setting_row_anchor_id(label))
                    .w_full()
                    .py(6.0 * density_scale)
                    .gap(4.0)
                    .child(
                        row().key(format!("{key}-row"))
                            .w_full()
                            .items_center()
                            .child(el().key(format!("{key}-l")).grow(1.0).child(
                                title_with_reset(key, label, sel != default_sel, group),
                            ))
                            .child(btns),
                    )
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted))
                    .into()
            };
            let tog = |key: &str, label: &str, caption: &str| -> El {
                let on = toggles.get(key).copied().unwrap_or(false);
                let kk = key.to_string();
                col().key(setting_row_anchor_id(label))
                    .w_full()
                    .py(6.0 * density_scale)
                    .gap(4.0)
                    .child(
                        row().key(format!("at-{key}-row"))
                            .w_full()
                            .items_center()
                            .child(el().key(format!("at-{key}-l")).grow(1.0).child(
                                text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                            ))
                            .child(
                                rune_kit::Switch::new(on).hide_label()
                                    .on_toggle(move |s: &mut ShellState| {
                                        toggle_setting_key(s, &kk);
                                    })
                                    .build(k),
                            ),
                    )
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted))
                    .into()
            };
            let intensity_slider = |key: &str, label: &str, caption: &str| -> El {
                let enabled = s_appearance_bg_style != 2;
                let value = s_appearance_bg_intensity;
                let track_w = 128.0f32;
                let ratio = (value as f32 - 10.0) / 90.0;
                let fill_w = track_w * ratio;
                let thumb_x = ((track_w - 20.0) * ratio).round();
                col().key(setting_row_anchor_id(label))
                    .w_full()
                    .py(6.0 * density_scale)
                    .gap(4.0)
                    .child(
                        row().key(format!("{key}-row"))
                            .w_full()
                            .items_center()
                            .child(el().key(format!("{key}-l")).grow(1.0).child(
                                title_with_reset(key, label, value != 100, "bgintensity"),
                            ))
                            .child(
                                row().key(format!("{key}-control"))
                                    .gap(8.0)
                                    .items_center()
                                    .child(
                                        el().key(format!("{key}-slider"))
                                            .w(track_w)
                                            .h(24.0)
                                            .label(label.to_string())
                                            .range_value(value as f64, 10.0, 100.0)
                                            .range_step(5.0)
                                            .a11y_value(format!("{value}%"))
                                            .disabled(!enabled)
                                            .opacity(if enabled { 1.0 } else { 0.64 })
                                            .child(
                                                el().key(format!("{key}-track"))
                                                    .pin(Some(0.0), Some(6.0), Some(0.0), None)
                                                    .h(12.0)
                                                    .radius(9999.0)
                                                    .fill(k.c.text_base.alpha(0.14)),
                                            )
                                            .child(
                                                el().key(format!("{key}-fill"))
                                                    .pin(Some(0.0), Some(6.0), None, None)
                                                    .w(fill_w)
                                                    .h(12.0)
                                                    .radius(9999.0)
                                                    .fill(k.c.bg_accent),
                                            )
                                            .child(
                                                el().key(format!("{key}-thumb"))
                                                    .pin(Some(thumb_x), Some(2.0), None, None)
                                                    .size(20.0, 20.0)
                                                    .radius(9999.0)
                                                    .fill(crate::theme::c("#ffffff"))
                                                    .shadow(1.0, 2.0, crate::theme::c("#000000").alpha(0.12)),
                                            )
                                            .on_drag(|s: &mut ShellState, d: &mut rune::Drag, _tx| {
                                                if s.appearance_bg_style == 2 {
                                                    return;
                                                }
                                                let raw = 10.0 + (d.x / d.w.max(1.0)).clamp(0.0, 1.0) as f64 * 90.0;
                                                set_backdrop_intensity(s, raw, d.phase == rune::Phase::Up);
                                            })
                                            .on_step(|s: &mut ShellState, delta, _tx| {
                                                if s.appearance_bg_style == 2 {
                                                    return;
                                                }
                                                let next = s.appearance_bg_intensity as i32 + delta * 5;
                                                set_backdrop_intensity(s, next as f64, true);
                                            })
                                            .on_step_limit(|s: &mut ShellState, max, _tx| {
                                                if s.appearance_bg_style == 2 {
                                                    return;
                                                }
                                                set_backdrop_intensity(s, if max { 100.0 } else { 10.0 }, true);
                                            })
                                            .on_set_value(|s: &mut ShellState, next, _tx| {
                                                if s.appearance_bg_style == 2 {
                                                    return;
                                                }
                                                set_backdrop_intensity(s, next, true);
                                            }),
                                    )
                                    .child(
                                        text(format!("{value}%"))
                                            .font(type_::MONO_CAPTION)
                                            .color(if enabled { k.c.text_muted } else { k.c.text_faint }),
                                    ),
                            ),
                    )
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted))
                    .into()
            };
            let terminal_row = |key: &str, label: &str, caption: &str, control: El, modified: bool, group: &str| -> El {
                col().key(setting_row_anchor_id(label))
                    .w_full()
                    .py(6.0 * density_scale)
                    .gap(4.0)
                    .child(
                        row().key(format!("{key}-row"))
                            .w_full()
                            .items_center()
                            .child(el().key(format!("{key}-l")).grow(1.0).child(
                                title_with_reset(key, label, modified, group),
                            ))
                            .child(control),
                    )
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted))
                    .into()
            };
            let terminal_font_size_control = row().key("terminal-font-size-control")
                .gap(6.0)
                .items_center()
                .child(
                    el().key("terminal-font-size-input-shell")
                        .w(72.0)
                        .h(30.0)
                        .px(8.0)
                        .radius(7.0)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_base)
                        .on_focus_within_change(|s: &mut ShellState, focused, _tx| {
                            if focused {
                                return;
                            }
                            let current = crate::terminal_emulator::normalize_terminal_font_size(Some(
                                s.terminal_font_size_px,
                            ));
                            s.terminal_font_size_input.amend_text(current.to_string());
                        })
                        .child(
                            rune::text_input(&s.terminal_font_size_input, type_::LABEL)
                                .key("terminal-font-size-input")
                                .single_line()
                                .w_full()
                                .label("Terminal font size in pixels")
                                .color(k.c.text_base)
                                .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                .on_edit(|s: &mut ShellState| &mut s.terminal_font_size_input)
                                .on_input_change(|s: &mut ShellState, _tx| {
                                    let digits: String = s
                                        .terminal_font_size_input
                                        .text
                                        .chars()
                                        .filter(|ch| ch.is_ascii_digit())
                                        .take(4)
                                        .collect();
                                    if digits != s.terminal_font_size_input.text {
                                        s.terminal_font_size_input.amend_text(digits.clone());
                                    }
                                    let Ok(parsed) = digits.parse::<u32>() else {
                                        return;
                                    };
                                    let normalized = if parsed < crate::terminal_emulator::TERMINAL_MIN_FONT_SIZE as u32 {
                                        crate::terminal_emulator::TERMINAL_MIN_FONT_SIZE
                                    } else if parsed > crate::terminal_emulator::TERMINAL_MAX_FONT_SIZE as u32 {
                                        crate::terminal_emulator::TERMINAL_MAX_FONT_SIZE
                                    } else {
                                        parsed as u16
                                    };
                                    if normalized.to_string() != s.terminal_font_size_input.text {
                                        s.terminal_font_size_input.amend_text(normalized.to_string());
                                    }
                                    if s.terminal_font_size_px != normalized {
                                        s.terminal_font_size_px = normalized;
                                        save_appearance_settings(s);
                                        apply_terminal_font_metrics(s);
                                    }
                                })
                                .on_submit(|s: &mut ShellState, _tx| {
                                    let normalized = crate::terminal_emulator::normalize_terminal_font_size(
                                        s.terminal_font_size_input.text.parse::<u16>().ok(),
                                    );
                                    s.terminal_font_size_input.amend_text(normalized.to_string());
                                    if s.terminal_font_size_px != normalized {
                                        s.terminal_font_size_px = normalized;
                                        save_appearance_settings(s);
                                        apply_terminal_font_metrics(s);
                                    }
                                }),
                        ),
                )
                .child(text("px".to_string()).font(type_::LABEL).color(k.c.text_muted));
            let font_query = s.terminal_font_family_input.text.trim().to_ascii_lowercase();
            let font_suggestions: Vec<&'static str> = [
                "JetBrains Mono",
                "Fira Code",
                "Cascadia Code",
                "SF Mono",
                "Menlo",
                "Source Code Pro",
                "IBM Plex Mono",
                "Hack",
                "Roboto Mono",
                "Ubuntu Mono",
                "Consolas",
            ]
            .into_iter()
            .filter(|name| font_query.is_empty() || name.to_ascii_lowercase().contains(&font_query))
            .collect();
            let mut suggestion_list = col().key("terminal-font-suggestion-list")
                .w(224.0)
                .max_h(176.0)
                .scroll(rune::ScrollSpec::default())
                .py(4.0)
                .gap(1.0)
                .radius(8.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base);
            if font_suggestions.is_empty() {
                suggestion_list = suggestion_list.child(
                    el().key("terminal-font-suggestion-empty")
                        .px(10.0)
                        .py(6.0)
                        .child(
                            text("No matching suggested fonts.".to_string())
                                .font(type_::MONO_CAPTION)
                                .color(k.c.text_muted),
                        ),
                );
            } else {
                for suggestion in font_suggestions {
                    suggestion_list = suggestion_list.child(
                        el().key(format!("terminal-font-suggestion-{suggestion}"))
                            .role("button")
                            .label(format!("Use terminal font {suggestion}"))
                            .w_full()
                            .px(10.0)
                            .py(5.0)
                            .radius(6.0)
                            .hover_fill(k.c.layer_02)
                            .child(text(suggestion.to_string()).font(type_::LABEL).color(k.c.text_base))
                            .on_press(move |s: &mut ShellState| {
                                s.terminal_font_family_input = TextEdit::new(suggestion);
                                save_appearance_settings(s);
                                apply_terminal_font_metrics(s);
                            }),
                    );
                }
            }
            let terminal_font_control = col().key("terminal-font-control")
                .gap(4.0)
                .child(
                    el().key("terminal-font-input-shell")
                        .w(224.0)
                        .h(30.0)
                        .px(8.0)
                        .radius(7.0)
                        .fill(k.c.layer_01)
                        .border(1.0, k.c.border_base)
                        .child(
                            rune::text_input(&s.terminal_font_family_input, type_::LABEL)
                                .key("terminal-font-family-input")
                                .single_line()
                                .w_full()
                                .label("Terminal font family")
                                .placeholder("Default (JetBrains Mono)", k.c.text_muted)
                                .color(k.c.text_base)
                                .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                .on_edit(|s: &mut ShellState| &mut s.terminal_font_family_input)
                                .on_input_change(|s: &mut ShellState, _tx| {
                                    let normalized = crate::terminal_emulator::normalize_terminal_font_family(
                                        &s.terminal_font_family_input.text,
                                    );
                                    if normalized != s.terminal_font_family_input.text {
                                        s.terminal_font_family_input.amend_text(normalized);
                                    }
                                    save_appearance_settings(s);
                                    apply_terminal_font_metrics(s);
                                }),
                        ),
                )
                .child(if s.terminal_font_family_input.focused {
                    row().key("terminal-font-suggestions-row")
                        .w_full()
                        .child(el().key("terminal-font-suggestions-spacer").grow(1.0))
                        .child(suggestion_list)
                        .into()
                } else {
                    el().key("terminal-font-suggestions-hidden").h(0.0)
                });
            let mode_lc = s_theme_mode.to_ascii_lowercase();
            let active_slot = if s_dark_theme { "Dark theme" } else { "Light theme" };
            let sep_color = if s_dark_theme { crate::theme::c("#222222") } else { k.c.border_base };
            let panel_bg = if s_dark_theme { crate::theme::c("#141414") } else { crate::theme::c("#ffffff") };
            let preview_bg = if s_dark_theme { crate::theme::c("#111111") } else { crate::theme::c("#f6f7f8") };
            let accent_hex = "#0169CC";
            let bg_hex = if s_dark_theme { "#111111" } else { "#FFFFFF" };
            let fg_hex = if s_dark_theme { "#FCFCFC" } else { "#111111" };
            col().key("sb-appearance")
                .gap(12.0)
                .child(
                    row().key("sr-theme-head")
                        .w_full()
                        .items_center()
                        .child(el().key("sr-th-l").grow(1.0).child(
                            text("Theme".to_string()).font(type_::LABEL).color(k.c.text_muted),
                        ))
                        .child(rune::icon(&rune_theme_opencode::icons::RESET, 11.0).color(k.c.text_muted)),
                )
                .child(
                    row().key(setting_row_anchor_id("Theme"))
                        .w_full()
                        .pb(6.0)
                        .child(
                            row().key("sr-theme-choices")
                                .gap(16.0)
                                .child(theme_thumb("System", mode_lc == "system", s_dark_theme, k))
                                .child(theme_thumb("Light", mode_lc == "light", s_dark_theme, k))
                                .child(theme_thumb("Dark", mode_lc == "dark", s_dark_theme, k)),
                        )
                        .into(),
                )
                .child(
                    col().key("sr-theme-card")
                        .w_full()
                        .radius(12.0)
                        .fill(panel_bg)
                        .border(1.0, sep_color)
                        .child(
                            col().key("sr-tc-head")
                                .w_full()
                                .px(16.0)
                                .py(14.0)
                                .gap(10.0)
                                .child(
                                    row().key("sr-lighttheme")
                                        .w_full()
                                        .items_center()
                                        .gap(10.0)
                                        .child(text(active_slot.to_string()).font(type_::LABEL).color(k.c.text_base))
                                        .child(text("Reset".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted))
                                        .child(el().key("sr-lt-sp").grow(1.0))
                                        .child(text("Import".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted))
                                        .child(text("Copy".to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted))
                                        .child(
                                            row().key("sr-lt-preset")
                                                .w(176.0)
                                                .h(28.0)
                                                .px(8.0)
                                                .gap(8.0)
                                                .radius(8.0)
                                                .items_center()
                                                .fill(preview_bg)
                                                .border(1.0, sep_color)
                                                .child(
                                                    el().key("sr-lt-aa")
                                                        .size(18.0, 18.0)
                                                        .radius(9999.0)
                                                        .fill(crate::theme::c("#0b2440"))
                                                        .center()
                                                        .child(text("Aa").font(rune::TextStyle::new(9.0, 600.0)).color(crate::theme::c("#4fa3ff"))),
                                                )
                                                .child(text("Codex".to_string()).font(type_::LABEL).color(k.c.text_base)),
                                        ),
                                )
                                .child(text("This is the active theme right now.").font(type_::MONO_CAPTION).color(k.c.text_muted))
                                .child(
                                    row().key("sr-accent-preview")
                                        .w_full()
                                        .px(12.0)
                                        .py(10.0)
                                        .radius(10.0)
                                        .fill(preview_bg)
                                        .border(1.0, sep_color)
                                        .items_center()
                                        .child(
                                            el().key("sr-ap-l").grow(1.0).child(
                                                text("Codex".to_string()).font(type_::LABEL).color(k.c.text_base),
                                            ),
                                        )
                                        .child(
                                            el().key("sr-ap-pill")
                                                .px(10.0)
                                                .py(4.0)
                                                .radius(6.0)
                                                .fill(crate::theme::c("#0169cc").alpha(0.18))
                                                .child(text("Accent preview".to_string()).font(type_::MONO_CAPTION).color(crate::theme::c("#3b9eff"))),
                                        ),
                                ),
                        )
                        .child(el().key("sr-tc-d1").w_full().h(1.0).fill(sep_color))
                        .child(el().key("sr-cap-accent-w").w_full().px(16.0).py(10.0).child(color_capsule("sr-cap-accent", "Accent", accent_hex, true, k)))
                        .child(el().key("sr-tc-d2").w_full().h(1.0).fill(sep_color))
                        .child(el().key("sr-cap-bg-w").w_full().px(16.0).py(10.0).child(color_capsule("sr-cap-bg", "Background", bg_hex, s_dark_theme, k)))
                        .child(el().key("sr-tc-d3").w_full().h(1.0).fill(sep_color))
                        .child(el().key("sr-cap-fg-w").w_full().px(16.0).py(10.0).child(color_capsule("sr-cap-fg", "Foreground", fg_hex, !s_dark_theme, k)))
                        .child(el().key("sr-tc-d4").w_full().h(1.0).fill(sep_color))
                        .child(
                            row().key("sr-ui-font")
                                .w_full()
                                .px(16.0)
                                .py(12.0)
                                .items_center()
                                .child(el().key("sr-uf-l").grow(1.0).child(
                                    text("UI font".to_string()).font(type_::LABEL).color(k.c.text_base),
                                ))
                                .child(
                                    col().key("sr-uf-r")
                                        .gap(4.0)
                                        .child(
                                            el().key("sr-uf-input")
                                                .w(176.0)
                                                .h(30.0)
                                                .px(10.0)
                                                .radius(8.0)
                                                .fill(preview_bg)
                                                .border(1.0, sep_color)
                                                .child(row().key("sr-uf-in-r").h_full().items_center().child(
                                                    text("System default".to_string()).font(type_::LABEL).color(k.c.text_muted),
                                                )),
                                        )
                                        .child(text("Use system UI font is on; theme fonts are not applied.").font(type_::MONO_CAPTION).color(k.c.text_muted)),
                                ),
                        ),
                )
                .child(subhead("Appearance effects"))
                .child(card("sb-ae-card", vec![
                    tog("translucent-sidebar", "Translucent sidebar", "Blend the sidebar with the desktop wallpaper using native system vibrancy."),
                    seg("sb-bgstyle", "Empty chat background", "Pick what renders behind an empty thread: the temple artwork, a soft gradient, or nothing.", &["Temple", "Gradient", "Off"], s_appearance_bg_style, "bgstyle", 0),
                    intensity_slider("sb-bgintensity", "Backdrop intensity", "How strongly the empty-chat backdrop artwork shows through."),
                    tog("trail-sound", "Message trail sound", "Make the message marks on the left of long threads play a soft tick as they pass."),
                ]))
                .child(subhead("Typography and spacing"))
                .child(card("sb-ts-card", vec![
                    tog("system-ui-font", "Use system UI font", "Ignore the theme's custom UI font and render interface text in the platform default."),
                    seg("sb-density", "UI density", "Control spacing in the sidebar, composer, chat gutters and lists.", &["Compact", "Comfortable", "Spacious"], s_appearance_density, "density", 1),
                    seg("sb-chatwidth", "Chat width", "Control how wide the chat column grows. Wide and full give tables more room.", &["Standard", "Wide", "Full"], s_appearance_chat_width, "chatwidth", 0),
                    settings_row("Base font size", "13 px", k),
                    terminal_row(
                        "sb-terminal-font-size",
                        "Terminal font size",
                        "Adjust terminal text independently from the app and chat font size.",
                        terminal_font_size_control,
                        s.terminal_font_size_px != crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE,
                        "termfontsize",
                    ),
                    terminal_row(
                        "sb-terminal-font",
                        "Terminal font",
                        "Type any monospace font installed on this device (e.g. Fira Code). Leave empty for the default. Fonts that aren't installed fall back to the system monospace.",
                        terminal_font_control,
                        !s.terminal_font_family_input.text.trim().is_empty(),
                        "termfont",
                    ),
                    tog("font-smoothing", "Font smoothing", "Use macOS-style antialiasing for lighter, crisper text rendering."),
                ]))
                .into()
        },
        "providers" => {
            // upstream: all providers listed with icon + name + status caption + toggle + chevron
            let mut listc = col().key("sb-providers").gap(2.0);
            for (prov, label) in [
                ("codex", "Codex"),
                ("claudeAgent", "Claude"),
                ("cursor", "Cursor"),
                ("antigravity", "Antigravity"),
                ("grok", "Grok"),
                ("droid", "Droid"),
                ("opencode", "OpenCode"),
                ("pi", "Pi"),
                ("commandcode", "Command Code"),
                ("devin", "Devin"),
                ("omp", "Oh My Pi"),
            ] {
                let failed = s_providers_failed.iter().any(|p| p == prov);
                let nmodels = s_models.iter().filter(|m| m.provider == prov).count();
                let known = nmodels > 0 || failed || prov == "codex" || prov == "claudeAgent";
                let prow = s_provider_rows.iter().find(|r| r.provider == prov || (prov == "claudeAgent" && r.provider == "claude"));
                let has_update = prow.map(|r| r.update_available).unwrap_or(false);
                let on = provider_enabled(s, prov);
                let status = if !on {
                    "Provider is disabled in Synara settings.".to_string()
                } else if let Some(r) = prow {
                    // upstream captions: version state verbatim.
                    if !r.installed {
                        if !r.message.is_empty() {
                            r.message.clone()
                        } else if !r.installed_version.is_empty() {
                            format!("Unavailable · Current v{}", r.installed_version)
                        } else {
                            "Unavailable".to_string()
                        }
                    } else if r.update_available && !r.installed_version.is_empty() {
                        format!("v{} -> v{}", r.installed_version, r.latest_version)
                    } else if !r.installed_version.is_empty() {
                        format!("Connected · Current v{}", r.installed_version)
                    } else if !r.message.is_empty() && (r.status == "warning" || r.status == "error" || r.auth_status != "authenticated") {
                        r.message.clone()
                    } else {
                        "Connected".to_string()
                    }
                } else if failed {
                    "CLI is not installed or not on PATH.".to_string()
                } else if nmodels > 0 {
                    format!("Connected — {nmodels} models")
                } else if known {
                    "Connected".to_string()
                } else {
                    "Unavailable".to_string()
                };
                listc = listc.child(
                    row().key(setting_row_anchor_id(label))
                        .w_full()
                        .py(8.0)
                        .gap(8.0)
                        .items_center()
                        .child(
                            text("\u{2261}".to_string())
                                .font(type_::LABEL)
                                .color(k.c.text_faint),
                        )
                        .child({
                            let ik = match prov {
                                "claudeAgent" => "claude",
                                "commandcode" => "commandcode",
                                other => other,
                            };
                            match crate::provider_icons::named(ik) {
                                Some(ic) => rune::icon(ic, 14.0).color(k.c.text_muted).into(),
                                None => el().key(format!("prov-{prov}-noicon")).w(14.0).into(),
                            }
                        })
                        .child(
                            col().key(format!("prov-{prov}-text"))
                                .grow(1.0)
                                .gap(2.0)
                                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                                .child(
                                    text(status).font(type_::MONO_CAPTION).color(if failed { k.c.text_faint } else { k.c.text_muted }),
                                ),
                        )
                        .child(
                            rune_kit::Switch::new(on).hide_label()
                                .on_toggle(move |s: &mut ShellState| {
                                    toggle_provider_enabled(s, prov);
                                })
                                .build(k),
                        )
                        .child(if has_update {
                            let prov_owned = prow.map(|r| r.provider.clone()).unwrap_or_else(|| prov.to_string());
                            el().key(format!("prov-update-{prov}"))
                                .role("button")
                                .label("Update")
                                .px(10.0)
                                .py(4.0)
                                .center()
                                .radius(7.0)
                                .border(1.0, k.c.border_base)
                                .fill(k.c.layer_02)
                                .child(
                                    text("Update".to_string())
                                        .font(type_::MONO_CAPTION)
                                        .color(k.c.text_base),
                                )
                                .on_press(move |s: &mut ShellState| {
                                    crate::commands::send(crate::commands::ShellCommand::UpdateProvider(prov_owned.clone()));
                                    s.toasts.push(crate::state::ToastRow {
                                        id: 950,
                                        title: "Provider update started".into(),
                                        body: "The CLI updates in the background.".into(),
                                        provider_actions: false,
                                        ..Default::default()
                                    });
                                })
                                .into()
                        } else {
                            el().key(format!("prov-noupdate-{prov}")).w(0.0).h(0.0).into()
                        })
                        .child(
                            rune::icon(&rune_kit::glyphs::CHEVRON_RIGHT, 11.0).color(k.c.text_faint),
                        ),
                );
            }
            col().key("sb-providers-wrap")
                .gap(4.0)
                .child(
                    row().key("sb-prov-headrow")
                        .w_full()
                        .items_center()
                        .child(set_subhead("Agents", k))
                        .child(el().key("sb-prov-headsp").grow(1.0))
                        .child(
                            el().key("prov-refresh")
                                .role("button")
                                .label("Refresh status")
                                .px(10.0)
                                .py(4.0)
                                .center()
                                .radius(7.0)
                                .child(
                                    text("Refresh status".to_string())
                                        .font(type_::MONO_CAPTION)
                                        .color(k.c.text_muted),
                                )
                                .on_press(|_s: &mut ShellState| {
                                    crate::commands::send(crate::commands::ShellCommand::RefreshProviders);
                                }),
                        ),
                )
                .child(set_card("sb-providers-card", k, density_scale, vec![listc.into()]))
                .into()
        }
        "general" => col().key("sb-general")
            .gap(4.0)
            .child(set_subhead("New chats", k))
            .child(set_card("sb-gen-newchats", k, density_scale, vec![
                default_new_chat_account_row(s, k),
                set_row_control("New threads", "Pick the default workspace mode for newly created draft threads.", "Local", k),
            ]))
            .child(set_subhead("Power", k))
            .child(set_card("sb-gen-power", k, density_scale, vec![
                set_row_segmented_with_status("Keep computer awake", "Uses macOS caffeinate. On: Keep this computer awake at all times. Agent: Keep this computer awake while an agent is working. Off: Let the system sleep normally.", Some("Off · Idle"), &["On", "Agent", "Off"], 2, k),
            ]))
            .child(set_subhead("Time", k))
            .child(set_card("sb-gen-time", k, density_scale, vec![
                set_row_control("Time format", "System default follows your browser or OS clock preference.", "System default", k),
            ]))
            .child(set_subhead("Getting started", k))
            .child(set_card("sb-gen-start", k, density_scale, vec![
                set_row_action("Welcome tour", "Replay the first-run setup: agents, account, iPhone pairing, and first project.", "Open welcome tour", k, |s| { s.onboarding_step = 0; }),
                set_row_action("App tour", "See where Activity, Tasks, Inbox, and Code review live.", "Replay tour", k, |s| { s.surface = "chat".into(); s.tour_step = 0; }),
            ]))
            .into(),
        "notifications" => col().key("sb-notifications")
            .gap(4.0)
            .child(set_subhead("Activity alerts", k))
            .child(set_card("sb-notif-activity", k, density_scale, vec![
                set_tog("notif-toast", "Activity toasts", "Show an in-app toast when a chat or managed terminal agent finishes or needs input.", k, toggles),
                set_tog("notif-desktop", "Desktop notifications", "Show an OS notification when a chat or managed terminal agent finishes or needs input while the app is in the background. Allow browser notifications to get alerts when chats or terminal agents finish or need input in the background.", k, toggles),
                set_tog("notif-subagents", "Wait for subagents", "Alert once the agent and all of its background subagents have finished. Turn this off to be alerted each time the agent or one of its subagents stops.", k, toggles),
            ]))
            .child(set_subhead("Sounds", k))
            .child(set_card("sb-notif-sounds", k, density_scale, vec![
                set_tog("appsnap-sound", "AppSnap capture sound", "Play a sound when an AppSnap is captured.", k, toggles),
            ]))
            .into(),
        "chats" => col().key("sb-chats")
            .gap(4.0)
            .child(set_subhead("Conversation", k))
            .child(set_card("sb-chats-conv", k, density_scale, vec![
                set_row_segmented("Follow-up behavior", "Choose whether messages sent during an active turn wait in the queue or steer the current run. Ctrl/Cmd+Enter uses the opposite behavior for one message.", &["Queue", "Steer"], 0, k),
                set_row_segmented("Side chat expiry", "Expire a side chat after it sits idle, unviewed and not running, for this long. Expired side chats are read-only and unload their provider session.", &["1 hour", "24 hours", "Never"], 2, k),
                set_row_control("Max title words", "Auto-generated thread titles use at most this many words. Titles you set yourself are not changed.", "6 words", k),
                set_row_segmented("Enter while dictating", "Choose what Enter does while a voice note is recording: stop and transcribe into the composer, or stop and send the message once it is transcribed.", &["Stop", "Stop and send"], 0, k),
                set_tog("chats-stream", "Assistant output", "Show token-by-token output while a response is in progress.", k, toggles),
                set_tog("chats-fold", "Fold finished turns", "Hide a finished turn's tool calls and intermediate messages behind a single \"Worked for…\" line. A turn stays open while it runs or while its background subagents are active.", k, toggles),
                set_tog("chats-move-top", "Move sent messages to top", "Move each sent message to the top of the conversation. Turn off to keep it at the bottom and follow replies as they stream.", k, toggles),
                set_tog("chats-suggestions", "Show suggestions", "After a reply finishes, show a predicted next message in the empty composer. Press Tab to insert it as a draft you can edit before sending.", k, toggles),
            ]))
            .child(set_subhead("Composer", k))
            .child(set_card("sb-chats-composer", k, density_scale, vec![
                set_tog("chats-effort-slider", "Show effort slider in the composer", "Show effort as a slider at the bottom of the composer's model picker, with fast mode and reset controls.", k, toggles),
                set_tog("chats-effort-bars", "Show effort bars in the composer", "Show reasoning effort as bars next to the model. Scroll over them or click a bar to change it.", k, toggles),
            ]))
            .child(set_subhead("Safety confirmations", k))
            .child(set_card("sb-chats-safety", k, density_scale, vec![
                set_tog("chats-confirm-archive", "Confirm thread archive", "Ask before archiving a thread.", k, toggles),
                set_tog("chats-confirm-delete", "Confirm thread deletion", "Ask before deleting a thread and its chat history.", k, toggles),
                set_tog("chats-confirm-terminal", "Confirm terminal tab close", "Ask before closing a terminal tab and clearing its history.", k, toggles),
            ]))
            .into(),
        "shortcuts" => {
            let shortcut_rows = shortcut_catalog_rows();
            let query = s.shortcuts_search_input.text.trim().to_lowercase();
            let mut rows = Vec::new();
            let family_member = |command: &str| {
                ["space.jump.", "threadTab.jump.", "thread.jump."]
                    .iter()
                    .filter_map(|prefix| command.strip_prefix(prefix))
                    .any(|digit| digit.len() == 1 && digit.bytes().all(|byte| (b'1'..=b'9').contains(&byte)))
            };
            let push_single_row = |rows: &mut Vec<El>, command: &str, label: &str, caption: &str| {
                let binding_refs = if s.keybindings_loaded {
                    crate::keybindings::visible_rules_for_command(&s.keybindings, command)
                } else {
                    Vec::new()
                };
                let labels = binding_refs
                    .iter()
                    .filter_map(|rule| rule.get("shortcut"))
                    .map(crate::keybindings::format_shortcut_label)
                    .collect::<Vec<_>>()
                    .join(" ");
                let haystack = format!("{label} {caption} {labels} {command}").to_lowercase();
                if !query.is_empty() && !haystack.contains(&query) {
                    return;
                }
                let bindings = binding_refs
                    .into_iter()
                    .map(|rule| {
                        let label = rule
                            .get("shortcut")
                            .map(crate::keybindings::format_shortcut_label)
                            .unwrap_or_else(|| "Unassigned".to_string());
                        (label, vec![rule.clone()])
                    })
                    .collect::<Vec<_>>();
                rows.push(set_row_shortcut(
                    label,
                    caption,
                    command,
                    vec![command.to_string()],
                    false,
                    bindings,
                    k,
                ));
            };

            for (command, label, caption, _fallback) in shortcut_rows.iter().copied() {
                if family_member(command) {
                    continue;
                }
                push_single_row(&mut rows, command, label, caption);
            }

            let family_specs: &[(&str, &str, &str)] = &[
                (
                    "thread.jump",
                    "Jump to visible thread 1–9",
                    "Focus a visible thread directly from the sidebar number row.",
                ),
                (
                    "space.jump",
                    "Jump to space 1–9",
                    "Switch straight to a tab of the space switcher. 1 is always Void.",
                ),
                (
                    "threadTab.jump",
                    "Jump to tab 1–9",
                    "Switch straight to an open thread tab, counted from the left.",
                ),
            ];
            for (prefix, label, caption) in family_specs {
                let commands = (1..=9)
                    .map(|number| format!("{prefix}.{number}"))
                    .collect::<Vec<_>>();
                let command_refs = commands.iter().map(String::as_str).collect::<Vec<_>>();
                let grouped = crate::keybindings::numbered_family_rule_groups(&s.keybindings, &command_refs);
                if let Some(groups) = grouped {
                    let bindings = groups
                        .into_iter()
                        .map(|rules| {
                            let keys = rules
                                .first()
                                .and_then(|rule| rule.get("shortcut"))
                                .map(crate::keybindings::format_shortcut_label)
                                .map(|lead| format!("{lead}–9"))
                                .unwrap_or_else(|| "Unassigned".to_string());
                            (keys, rules)
                        })
                        .collect::<Vec<_>>();
                    let key_text = bindings
                        .iter()
                        .map(|(keys, _)| keys.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let haystack = format!("{label} {caption} {key_text} {}", commands.join(" "))
                        .to_lowercase();
                    if query.is_empty() || haystack.contains(&query) {
                        rows.push(set_row_shortcut(
                            label,
                            caption,
                            prefix,
                            commands.clone(),
                            true,
                            bindings,
                            k,
                        ));
                    }
                } else {
                    for command in &commands {
                        if let Some((member_command, member_label, member_caption, _)) = shortcut_rows
                            .iter()
                            .find(|(candidate, _, _, _)| *candidate == command.as_str())
                        {
                            push_single_row(&mut rows, member_command, member_label, member_caption);
                        }
                    }
                }
            }
            let mut panel = col().key("sb-keyboard")
                .gap(4.0)
                .child(
                    row().key("sb-kb-search")
                        .w_full()
                        .mb(8.0)
                        .px(10.0)
                        .py(6.0)
                        .radius(8.0)
                        .border(1.0, if s.shortcuts_search_input.focused { k.c.border_focus } else { k.c.border_base })
                        .fill(k.c.layer_01)
                        .gap(8.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 11.0).color(k.c.text_faint))
                        .child(
                            rune::text_input(&s.shortcuts_search_input, type_::LABEL)
                                .key("shortcuts-search-input")
                                .label("Search shortcuts")
                                .placeholder("Search shortcuts", k.c.text_faint)
                                .grow(1.0)
                                .color(k.c.text_base)
                                .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                .on_edit(|s: &mut ShellState| &mut s.shortcuts_search_input),
                        )
                );
            if rows.is_empty() {
                panel = panel.child(
                    text(format!("No shortcuts match \"{query}\""))
                        .font(type_::LABEL)
                        .color(k.c.text_faint),
                );
            } else {
                panel = panel.child(set_card("sb-kb-main", k, density_scale, rows));
            }
            panel
                .child(set_subhead("Keybindings file", k))
                .child(set_card("sb-kb-file", k, density_scale, vec![keybindings_file_row(s, k)]))
                .into()
        }
        "usage" => col().key("sb-usage")
            .gap(4.0)
            .child(
                row().key("usage-tabs")
                    .gap(14.0)
                    .pb(6.0)
                    .child(
                        col().key("usage-tab-overview")
                            .gap(3.0)
                            .child(text("Overview".to_string()).font(type_::LABEL).color(k.c.text_base))
                            .child(el().key("usage-tab-ov-line").h(2.0).w(44.0).fill(crate::theme::c(if s_dark_theme { "#f5f5f5" } else { "#0e0e0e" }))),
                    )
                    .child(
                        text("Analytics".to_string()).font(type_::LABEL).color(k.c.text_faint),
                    ),
            )
            .child(set_subhead("Sidebar · up to 4 accounts", k))
            .child(set_card("sb-usage-providers", k, density_scale, [
                ("usage-side-codex", "Codex", "codex", "codex"),
                ("usage-side-claude", "Claude", "claude", "claudeAgent"),
                ("usage-side-cursor", "Cursor", "cursor", "cursor"),
                ("usage-side-antigravity", "Antigravity", "antigravity", "antigravity"),
                ("usage-side-grok", "Grok", "grok", "grok"),
                ("usage-side-droid", "Droid", "droid", "droid"),
                ("usage-side-opencode", "OpenCode", "opencode", "opencode"),
                ("usage-side-pi", "Pi", "pi", "pi"),
                ("usage-side-devin", "Devin", "devin", "devin"),
            ]
                .into_iter()
                .filter(|(_, _, _, provider)| provider_enabled(s, provider))
                .map(|(key, label, icon, _)| set_tog_slim(key, label, icon, k, toggles))
                .collect::<Vec<_>>()))
            .child(set_subhead("Usage popovers", k))
            .child(set_card("sb-usage-popovers", k, density_scale, [
                ("usage-popovers", "Usage popovers", "Show a usage summary when opening a provider or the composer model picker.", None),
                ("usage-details-default", "Show details by default", "Show usage details by default in usage popovers.", None),
                ("usage-banked-resets", "Show banked resets", "Show banked resets in usage popovers.", Some("codex")),
                ("usage-credits-totals", "Show credits and token totals", "Show credits and token totals in usage popovers.", None),
            ]
                .into_iter()
                .filter(|(_, _, _, provider)| provider.is_none_or(|provider| provider_enabled(s, provider)))
                .map(|(key, label, caption, _)| set_tog(key, label, caption, k, toggles))
                .collect::<Vec<_>>()))
            .child(set_subhead("Ring", k))
            .child(set_card("sb-usage-sidebar", k, density_scale, vec![
                set_row_segmented("Sidebar usage rings", "Show both limits as two rings, or a single ring for one of them.", &["Both", "5h", "Weekly"], 0, k),
                set_tog("usage-sidebar-bottom", "Show usage at the bottom of the sidebar", "Show usage at the bottom of the sidebar.", k, toggles),
            ]))
            .child(set_subhead("When you hit a limit", k))
            .child(set_card("sb-usage-limits", k, density_scale, vec![
                set_tog("usage-rate-warnings", "Rate limit warnings", "Warn when a provider reports that you are close to a rate limit.", k, toggles),
                settings_caption("No usage data reported yet.", k),
            ]))
            .into(),
        "layout" => {
            // upstream Layout panel verbatim from the reference capture: eyebrow-labelled
            // cards, two-column toggle grids, captioned rows, real switches.
            let get = |key: &str| toggles.get(key).copied().unwrap_or(false);
            let trow = |key: &'static str, label: &'static str| -> El {
                let on = get(key);
                row().key(setting_row_anchor_id(label))
                    .w_full()
                    .py(5.0)
                    .items_center()
                    .child(
                        text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                    )
                    .child(el().key(format!("lt-sp-{key}")).grow(1.0))
                    .child(
                        rune_kit::Switch::new(on)
                            .label(label)
                            .hide_label()
                            .on_toggle(move |s: &mut ShellState| {
                                toggle_setting_key(s, key);
                            })
                            .build(k),
                    )
            };
            let eyebrow = |txt: &'static str, key: &'static str| -> El {
                el().key(format!("leye-{key}")).pt(10.0).pb(4.0).child(
                    text(txt.to_string()).font(type_::SECTION).color(k.c.text_faint),
                )
            };
            let card = |key: &'static str, children: Vec<El>| -> El {
                let mut c = col().key(format!("lcard-{key}"))
                    .w_full()
                    .px(14.0)
                    .py(8.0)
                    .gap(2.0)
                    .radius(12.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base);
                for ch in children {
                    c = c.child(ch);
                }
                c.into()
            };
            let subhead = |txt: &'static str, key: &'static str| -> El {
                el().key(format!("lsub-{key}")).pt(8.0).pb(2.0).child(
                    text(txt.to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint),
                )
            };
            let grid2 = |rows: &[(&'static str, &'static str)], key: &'static str| -> El {
                // upstream two-column layout: pairs per row.
                let mut g = col().key(format!("lgrid-{key}")).w_full();
                for pair in rows.chunks(2) {
                    let mut r = row().key(format!("lgrid-{key}-{}", pair[0].0)).w_full();
                    for (kkey, label) in pair {
                        // upstream grid cells: label followed closely by the switch.
                        let on = get(kkey);
                        let kk: &'static str = kkey;
                        r = r.child(
                            el().key(format!("lcell-{kkey}")).w(250.0).child(
                                row().key(format!("ltg-{kkey}"))
                                    .py(5.0)
                                    .gap(10.0)
                                    .items_center()
                                    .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                                    .child(
                                        rune_kit::Switch::new(on)
                                            .label(*label)
                                            .hide_label()
                                            .on_toggle(move |s: &mut ShellState| {
                                                toggle_setting_key(s, kk);
                                            })
                                            .build(k),
                                    ),
                            ),
                        );
                    }
                    g = g.child(r);
                }
                g.into()
            };
            let env_card = card("env", vec![
                trow("env-open-default", "Open by default"),
                el().key("lenv-cap").w_full().pb(4.0).child(
                    text("Open the chat Environment panel automatically on normal threads. When off, the panel stays closed until you open it. Your last open/close also updates this preference.".to_string()).w(560.0).wrap()
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_muted),
                ),
                subhead("Code and status", "cs"),
                grid2(&[
                    ("env-subagents", "Subagents"), ("env-usage", "Usage"),
                    ("env-repository", "Repository"), ("env-pull-request", "Pull request"),
                    ("env-editor", "Editor"), ("env-actions", "Actions"),
                ], "cs"),
                subhead("Context and notes", "cn"),
                grid2(&[
                    ("env-recap", "Recap"), ("env-pinned-messages", "Pinned messages"),
                    ("env-project-instructions", "Project instructions"), ("env-notepad", "Notepad"),
                ], "cn"),
            ]);
            let topbar_card = card("topbar", vec![
                trow("topbar-thread-tabs", "Thread tabs"),
                el().key("ltb-cap1").w_full().pb(4.0).child(
                    text("Show open threads as tabs in the chat header. Turn off to show only the current thread's title.".to_string()).w(560.0).wrap()
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_muted),
                ),
                trow("topbar-handoff", "Hand off"),
                el().key("ltb-cap2").w_full().pb(4.0).child(
                    text("Show the Hand off button in the chat top bar. Handoff stays available from a thread's sidebar menu and the composer's model picker.".to_string()).w(560.0).wrap()
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_muted),
                ),
                trow("topbar-project-actions", "Project actions"),
                el().key("ltb-cap3").w_full().pb(4.0).child(
                    text("Show the selected project's actions in the chat top bar. When off, actions still run from their keybindings and the Environment panel's Actions section.".to_string()).w(560.0).wrap()
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_muted),
                ),
            ]);
            let org_card = set_card("sb-layout-org", k, density_scale, vec![
                set_row_control("Project order", "Controls how projects are arranged in the main sidebar.", "Manual order", k),
                set_row_control("Thread order", "Controls how threads are arranged inside each project in the main sidebar.", "Recently active", k),
                set_tog("layout-working-top", "Working and unread on top", "With Recently active order, move working and unread threads above the rest. The list holds still while your pointer is over it.", k, toggles),
            ]);
            let sect_card = set_card("sb-layout-sect", k, density_scale, vec![
                set_tog("layout-sect-chats", "Chats", "Show the standalone Chats list in the sidebar footer (chats not tied to a project).", k, toggles),
                set_tog("layout-sect-hubs", "Hubs", "Show the Hubs tab in the sidebar switcher.", k, toggles),
                set_tog("layout-sect-automation", "Automation runs", "Show the thread each standalone automation run creates. Runs stay listed on the automation's page either way; threads owned by dedicated or heartbeat automations always stay visible.", k, toggles),
            ]);
            col().key("sb-layout")
                .gap(4.0)
                .child(eyebrow("Sidebar organization", "org"))
                .child(org_card)
                .child(eyebrow("Sidebar sections", "sect"))
                .child(sect_card)
                .child(eyebrow("Environment panel", "env"))
                .child(env_card)
                .child(eyebrow("Chat top bar", "topbar"))
                .child(topbar_card)
                .into()
        }

"connectors" => col().key("sb-connectors")
            .gap(4.0)
            .child(set_subhead("Connectors", k))
            .child(set_card("sb-conn-main", k, density_scale, vec![
                settings_row("Search connectors", "", k),
                settings_row("Add custom", "Add", k),
                settings_caption("Agents in new chats can use the services you connect here. Popular connectors are suggested below; use Add custom for any MCP server URL.", k),
            ]))
            .child(set_subhead("Popular connectors", k))
            .child(connectors_grid(k))
            .child(settings_caption("No connectors match? Use Add custom to connect any MCP server.", k))
            .into(),
        "devices" => col().key("sb-devices")
            .gap(4.0)
            .child(set_subhead("Connections", k))
            .child(set_card("sb-devices-main", k, density_scale, vec![
                settings_row("Unavailable in this build", "", k),
                settings_caption("Remote connections require the Node 24 server runtime.", k),
            ]))
            .into(),
        "computer" => {
            let cdp_ok = browserhost_rs::cdp::cdp_available();
            let vault_summary = match browserhost_rs::cdp::shared_browser_vault() {
                Ok(v) => match v.snapshot() {
                    Ok(snap) => {
                        let unlocked = snap.get("unlocked").and_then(|x| x.as_bool()).unwrap_or(false);
                        let count = snap.get("logins").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
                        if unlocked {
                            format!("Unlocked · {count} saved")
                        } else {
                            format!("Locked · {count} saved")
                        }
                    }
                    Err(_) => "Ready".to_string(),
                },
                Err(_) => "Unavailable".to_string(),
            };
            col().key("sb-computer")
                .gap(4.0)
                .child(set_subhead("Browser runtime (Ego Lite & Obscura)", k))
                .child(set_card("sb-computer-browser", k, density_scale, vec![
                    settings_row("Exposed browser (dock / sidebar)", if cdp_ok { "Ego Lite (Chrome CDP)" } else { "WKWebView (fallback)" }, k),
                    settings_row("Headless agent browser", if cdp_ok { "Obscura (headless CDP)" } else { "Chrome not found" }, k),
                    settings_row("Fallback engine", "WKWebView (native macOS)", k),
                    settings_row("Browser credential vault", &vault_summary, k),
                    settings_caption("Ego Lite is exposed in the sidebar/dock for interactive browsing, Obscura runs headless for agent automation, and WKWebView is used automatically as fallback.", k),
                ]))
                .child(set_subhead("Computer control", k))
                .child(set_card("sb-computer-main", k, density_scale, vec![
                    set_tog("computer-preview", "Live preview", "Show the live preview the first time an agent acts on the desktop.", k, toggles),
                    settings_row("Cursor colors", "#rrggbb", k),
                    settings_caption("The agent pointer follows your theme accent by default. Custom colors override it per cursor role.", k),
                    settings_row("Audit history", "View", k),
                    settings_caption("The agent shares your Mac desktop and works in the background. Every computer action the agent takes is logged with a screenshot.", k),
                ]))
                .child(set_subhead("Desktop abilities", k))
                .child(set_card("sb-computer-abilities", k, density_scale, vec![
                    settings_row("Screen capture", "Checking\u{2026}", k),
                    settings_row("Accessibility", "Checking\u{2026}", k),
                    settings_caption("The agent can act on the desktop but cannot see it until screen capture is allowed in System Settings.", k),
                ]))
                .into()
        },
        "integrations" => col().key("sb-integrations")
            .gap(4.0)
            .child(set_subhead("Connect a coding agent", k))
            .child(set_card("sb-int-main", k, density_scale, vec![
                settings_row("Access all of Synara", "", k),
                settings_caption("The agent can discover and work in every project, including creating and following Synara tasks.", k),
                settings_row("1. Give your agent this prompt", "Copy", k),
                settings_caption("Copy the prompt and paste it into the agent you want to connect.", k),
                settings_row("2. Try it", "", k),
                settings_caption("Open a new chat in the agent you just connected and send it a task.", k),
                settings_row("Create connection", "Create", k),
                settings_caption("The connection lasts 30 days and can be revoked at any time.", k),
            ]))
            .child(set_subhead("Connected agents", k))
            .child(set_card("sb-int-agents", k, density_scale, vec![
                settings_row("No connected agents", "", k),
                settings_caption("Agents you connect appear here with their connection status and expiry.", k),
            ]))
            .into(),
        "appsnap" => col().key("sb-appsnap")
            .gap(4.0)
            .child(set_subhead("AppSnap", k))
            .child(set_card("sb-appsnap-main", k, density_scale, vec![
                set_tog("appsnap-sound", "Capture sound", "Play a sound when an AppSnap is captured.", k, toggles),
                settings_row("Capture shortcut", platform_shortcut_label("\u{21e7}\u{2318}S", "Ctrl+Shift+S"), k),
                settings_row("Screen recording", "Permission granted", k),
                settings_row("Input Monitoring", "Grant", k),
                settings_caption("Lets Synara notice the double-Option chord while another app owns the keyboard. Use Grant next to a permission to walk through setup.", k),
                settings_row("Recheck permissions", "Recheck", k),
                settings_caption("AppSnap captures a window and attaches it to the composer so the agent can see it.", k),
            ]))
            .into(),
        "archive" => col().key("sb-archive-unreachable").into(),
        "profile" => col().key("sb-profile")
            .gap(4.0)
            .child(set_subhead("Synara account", k))
            .child(set_card("sb-profile-account", k, density_scale, vec![
                settings_row("Account", "Not signed in", k),
                settings_caption("Sign in to sync your profile and share your stats.", k),
            ]))
            .child(set_subhead("Activity insights", k))
            .child(set_card("sb-profile-stats", k, density_scale, vec![
                settings_row("Lifetime tokens", "\u{2014}", k),
                settings_row("Total prompts", "\u{2014}", k),
                settings_row("Current streak", "\u{2014}", k),
                settings_row("Longest streak", "\u{2014}", k),
                settings_row("Peak day", "\u{2014}", k),
                settings_row("Most used provider", "\u{2014}", k),
                settings_row("Total threads", "\u{2014}", k),
                settings_row("Total skills used", "\u{2014}", k),
                settings_caption("Claude token totals use verifiable records. Older history and other providers are estimates.", k),
            ]))
            .into(),
        "accounts" => col().key("sb-accounts")
            .gap(4.0)
            .child(set_subhead("Accounts", k))
            .child(set_card("sb-accounts-main", k, density_scale, vec![
                settings_row("Command Code", "Connected", k),
                settings_row("Codex", "Not installed", k),
                settings_row("Claude", "Not installed", k),
                settings_caption("Enable an agent under Providers to add its accounts. Not installed agents can be installed under Providers to add their accounts.", k),
            ]))
            .child(set_card("sb-accounts-footnote", k, density_scale, vec![
                settings_caption("A chat stays on the account it started with. Pick the account for a new chat in the model picker.", k),
            ]))
            .into(),
        "models" => {
            let mut rows: Vec<El> = Vec::new();
            for m in s_models
                .iter()
                .filter(|model| provider_enabled(s, &model.provider))
                .take(20)
            {
                rows.push(settings_row(&m.slug, &m.provider, k));
            }
            if rows.is_empty() {
                rows.push(settings_row("No models", "Connect or enable a provider", k));
            }
            col().key("sb-models-wrap")
                .gap(4.0)
                .child(set_subhead("Generation defaults", k))
                .child(set_card("sb-models-gen", k, density_scale, vec![
                    set_row_control("Source control writing style", "In each project, matches recent change descriptions and change request titles.", "Repository conventions", k),
                    set_tog("models-attribution", "Add Synara attribution", "Adds a \"Created with Synara\" link to the end of pull request descriptions that Synara creates. Commits and branch names are never changed.", k, toggles),
                    set_row_control("Git writing model", "Used for generated commit messages, PR titles, and branch names.", "GPT-6 Luna", k),
                ]))
                .child(set_subhead("Custom models", k))
                .child(set_card("sb-models-custom", k, density_scale, vec![
                    set_row_control("Saved model slugs", "Add custom model slugs for supported providers.", "+ Add", k),
                ]))
                .child(set_subhead("Available models", k))
                .child(set_card("sb-models-card", k, density_scale, rows))
                .into()
        }
        "skills" => {
            let inst_count = s_installed_plugins_len;
            col().key("sb-skills")
                .gap(4.0)
                .child(set_subhead("Portable skills & plugins", k))
                .child(set_card("sb-skills-folder", k, density_scale, vec![
                    settings_row("Synara skills folder", &format!("{inst_count} installed"), k),
                    settings_caption("Skills placed here are available on every provider. When a provider already ships its own copy of a skill, that copy is used, otherwise Synara's copy is the fallback.", k),
                    row().key("sb-skills-browse-row")
                        .w_full()
                        .py(6.0)
                        .items_center()
                        .child(text("~/.synara/skills").font(type_::MONO_CAPTION).color(k.c.text_muted))
                        .child(el().key("sb-skills-sp").grow(1.0))
                        .child(
                            el().key("sb-skills-open-library")
                                .role("button")
                                .label("Browse Plugins & Skills")
                                .px(10.0)
                                .py(4.0)
                                .radius(6.0)
                                .fill(crate::theme::c("#0169cc").alpha(0.20))
                                .border(1.0, crate::theme::c("#0169cc"))
                                .child(text("Open Plugin Library →").font(type_::MONO_CAPTION).color(k.c.text_base))
                                .on_press(|s: &mut ShellState| {
                                    s.plugins_provider_filter = plugin_library_preferred_provider(s);
                                    s.surface = "plugins".into();
                                    crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                                }),
                        )
                        .into(),
                ]))
                .child(set_subhead("Skills", k))
                .child(set_card("sb-skills-list", k, density_scale, vec![
                    settings_row("Active skills & plugins", &format!("{inst_count} enabled"), k),
                    settings_caption("Add a skill folder containing a SKILL.md to the Synara skills folder above, or install skills for any supported provider.", k),
                ]))
                .into()
        },
        "privacy" => col().key("sb-privacy")
            .gap(4.0)
            .child(set_subhead("Privacy", k))
            .child(set_card("sb-privacy-main", k, density_scale, vec![
                set_tog("privacy-error-reports", "Share error reports", "Send anonymized crash and error reports to help fix bugs. Never includes chat content, prompts, file contents or credentials.", k, toggles),
                set_tog("privacy-usage-stats", "Share usage statistics", "Send anonymized product usage statistics. Never includes chat content, prompts, file contents or credentials.", k, toggles),
            ]))
            .into(),
        "advanced" => col().key("sb-advanced")
            .gap(4.0)
            .child(set_subhead("Developer tools", k))
            .child(set_card("sb-adv-dev", k, density_scale, vec![
                settings_row("Keybindings file", "Open", k),
                settings_caption("Open the persisted keybindings.json file to edit advanced bindings directly. Opens in your preferred editor.", k),
                settings_row("Version", "View release history", k),
                settings_caption("A running log of every update, newest first.", k),
            ]))
            .child(set_subhead("Recovery tools", k))
            .child(set_card("sb-adv-recovery", k, density_scale, vec![
                settings_row("Repair local state", "Repair", k),
                settings_caption("Rebuild local project indexes without clearing existing chats when the local state looks inconsistent.", k),
                settings_row("Restore defaults", "Restore", k),
            ]))
            .child(set_subhead("Session", k))
            .child(set_card("sb-adv-session", k, density_scale, vec![
                settings_row("Sign out", "Sign out", k),
                settings_caption("Revoke this browser session and close every live Synara connection it owns.", k),
            ]))
            .into(),
        "worktrees" => col().key("sb-worktrees")
            .gap(4.0)
            .child(set_subhead("Conversations", k))
            .child(set_card("sb-wt-conv", k, density_scale, vec![
                set_tog("wt-delete-on-archive", "Delete worktree on archive", "After Archive's Undo period, remove a clean worktree only if the task has stopped and no other task uses it. Its branch remains available for recovery.", k, toggles),
                set_tog("wt-shared-checkout", "Use the shared local checkout", "Share dependencies and build outputs across worktrees of the same project instead of copying them into each one.", k, toggles),
                settings_row("Shared credential directory", "Optional", k),
                settings_caption("No app-managed worktrees found yet.", k),
            ]))
            .into(),
        "about" => col().key("sb-about")
            .gap(4.0)
            .child(settings_row("Version", "0.1.0", k))
            .child(settings_row("Channel", "Stable", k))
            .into(),
        _ => col().key(format!("sb-{section}"))
            .child(
                text("Nothing here yet.".to_string())
                    .font(type_::LABEL)
                    .color(k.c.text_faint),
            )
            .into(),
    }
}



fn color_capsule(key: &str, label: &str, hex: &str, dark_fill: bool, k: &Kit) -> El {
    let swatch = crate::theme::c(&hex.to_lowercase());
    let text_col = if dark_fill { crate::theme::c("#f5f5f5") } else { crate::theme::c("#141414") };
    row().key(key)
        .w_full()
        .py(6.0)
        .items_center()
        .child(
            el().key(format!("{key}-l")).grow(1.0).child(
                text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
            ),
        )
        .child(
            row().key(format!("{key}-cap"))
                .w(176.0)
                .h(30.0)
                .px(10.0)
                .gap(8.0)
                .radius(8.0)
                .items_center()
                .fill(swatch)
                .border(1.0, k.c.border_base)
                .child(
                    el().key(format!("{key}-dot"))
                        .size(14.0, 14.0)
                        .radius(9999.0)
                        .border(1.0, text_col.alpha(0.35)),
                )
                .child(
                    text(hex.to_string())
                        .font(type_::MONO_CAPTION)
                        .color(text_col),
                ),
        )
        .into()
}

fn theme_thumb(kind: &str, active: bool, current_dark: bool, k: &Kit) -> El {
    let active_border = if current_dark { crate::theme::c("#f5f5f5") } else { crate::theme::c("#171717") };
    let light_outer = crate::theme::c("#ececec");
    let light_card = crate::theme::c("#ffffff");
    let light_line = crate::theme::c("#d4d4d4");
    let dark_outer = crate::theme::c("#565656");
    let dark_card = crate::theme::c("#2d2d2d");
    let dark_inner = crate::theme::c("#3a3a3a");
    let dark_line = crate::theme::c("#686868");
    let mock_pane = |outer: Color, card: Color, inner: Color, line: Color, key: &str, w: f32| -> El {
        el().key(format!("tt-{key}"))
            .w(w)
            .h_full()
            .fill(outer)
            .pt(14.0)
            .px(14.0)
            .child(
                col().key(format!("tt-{key}-win"))
                    .w_full()
                    .h_full()
                    .corners([10.0, 10.0, 0.0, 0.0])
                    .fill(card)
                    .px(14.0)
                    .pt(14.0)
                    .gap(10.0)
                    .child(
                        col().key(format!("tt-{key}-hdr"))
                            .items_center()
                            .gap(4.0)
                            .child(el().key(format!("tt-{key}-h1")).h(3.0).w((w * 0.30).min(56.0)).radius(1.5).fill(line))
                            .child(el().key(format!("tt-{key}-h2")).h(2.5).w((w * 0.42).min(78.0)).radius(1.25).fill(inner)),
                    )
                    .child(
                        col().key(format!("tt-{key}-body"))
                            .w_full()
                            .grow(1.0)
                            .corners([6.0, 6.0, 0.0, 0.0])
                            .fill(inner)
                            .px(12.0)
                            .pt(12.0)
                            .gap(9.0)
                            .child(el().key(format!("tt-{key}-l1")).h(3.0).w((w * 0.28).min(48.0)).radius(1.5).fill(line))
                            .child(el().key(format!("tt-{key}-l2")).h(3.0).w((w * 0.24).min(42.0)).radius(1.5).fill(line))
                            .child(el().key(format!("tt-{key}-l3")).h(3.0).w((w * 0.26).min(46.0)).radius(1.5).fill(line))
                            .child(el().key(format!("tt-{key}-l4")).h(3.0).w((w * 0.22).min(38.0)).radius(1.5).fill(line)),
                    ),
            )
            .into()
    };
    let body: El = match kind {
        "Light" => mock_pane(light_outer, light_card, crate::theme::c("#f6f6f6"), light_line, "light", 190.0),
        "Dark" => mock_pane(dark_outer, dark_card, dark_inner, dark_line, "dark", 190.0),
        _ => row().key("tt-system")
            .w(190.0)
            .h_full()
            .child(mock_pane(light_outer, light_card, crate::theme::c("#f6f6f6"), light_line, "sysl", 95.0))
            .child(mock_pane(dark_outer, dark_card, dark_inner, dark_line, "sysd", 95.0))
            .into(),
    };
    let kind_owned = kind.to_string();
    let card = el().key(format!("tt-card-{kind}"))
        .role("button")
        .label(format!("{kind} theme"))
        .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
            set_theme_mode_preference(s, tx, &kind_owned.to_ascii_lowercase());
        });
    card.child(
        col().key(format!("tt-col-{kind}"))
            .gap(8.0)
            .child(
                el().key(format!("tt-frame-{kind}"))
                    .size(200.0, 134.0)
                    .radius(12.0)
                    .border(if active { 2.0 } else { 1.0 }, if active { active_border } else { k.c.border_base })
                    .center()
                    .child(body),
            )
            .child(
                row().key(format!("tt-label-{kind}")).w(200.0).center().child(
                    text(kind.to_string()).font(type_::LABEL).color(if active { k.c.text_base } else { k.c.text_muted }),
                ),
            ),
    )
}

fn settings_row(label: &str, value: &str, k: &Kit) -> El {
    row().key(setting_row_anchor_id(label))
        .w_full()
        .py(8.0)
        .items_center()
        .child(
            el().key(format!("sr-{label}-l")).grow(1.0).child(
                text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
            ),
        )
        .child(
            text(value.to_string()).font(type_::LABEL).color(k.c.text_muted),
        )
        .into()
}

fn settings_caption(label: &str, k: &Kit) -> El {
    el().key(format!("sgc-{label}"))
        .w_full()
        .pb(6.0)
        .child(
            text(label.to_string()).w(560.0).wrap().font(type_::MONO_CAPTION).color(k.c.text_muted),
        )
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

fn cr_merge_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream "Merge actions": merge commit / squash / rebase, each merging with that method.
    if !s.cr_merge_menu_open {
        return el().key("cr-merge-menu-none");
    }
    let mut panel = col().key("cr-merge-menu")
        .w(200.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);
    for (method, label) in [("merge", "Create a merge commit"), ("squash", "Squash and merge"), ("rebase", "Rebase and merge")] {
        let sel = s.review_selected.clone().unwrap_or_default();
        panel = panel.child(
            row().key(format!("cr-merge-method-{method}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.cr_merge_menu_open = false;
                    let parts: Vec<&str> = sel.splitn(3, ':').collect();
                    if parts.len() == 3 {
                        if let Ok(num) = parts[2].parse::<i64>() {
                            crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, "merge".into(), "pullRequest".into(), method.into()));
                        }
                    }
                }),
        );
    }
    rune_kit::popover::anchored(k, panel, "cr-merge-chevron-btn", rune_kit::Placement::BottomEnd, 4.0)
}

fn cr_detail_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream detail "…" menu: Copy link / Open on GitHub / Close or Reopen.
    if !s.cr_detail_menu_open {
        return el().key("cr-detail-menu-none");
    }
    let sel = s.review_selected.clone().unwrap_or_default();
    let url = {
        let parts: Vec<&str> = sel.splitn(3, ':').collect();
        if parts.len() == 3 {
            format!("https://github.com/{}/pull/{}", parts[1], parts[2])
        } else {
            String::new()
        }
    };
    let mut panel = col().key("cr-detail-menu")
        .w(200.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);
    let url_copy = url.clone();
    panel = panel.child(
        row().key("cr-detail-copy-link")
            .role("button")
            .label("Copy link".to_string())
            .w_full()
            .px(10.0)
            .py(5.0)
            .radius(6.0)
            .child(text("Copy link").font(type_::LABEL).color(k.c.text_base))
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                s.cr_detail_menu_open = false;
                tx.copy(url_copy.clone());
            }),
    );
    let url_open = url.clone();
    panel = panel.child(
        row().key("cr-detail-open-github")
            .role("button")
            .label("Open on GitHub".to_string())
            .w_full()
            .px(10.0)
            .py(5.0)
            .radius(6.0)
            .child(text("Open on GitHub").font(type_::LABEL).color(k.c.text_base))
            .on_press(move |s: &mut ShellState| {
                s.cr_detail_menu_open = false;
                let _ = std::process::Command::new("open").arg(url_open.clone()).spawn();
            }),
    );
    if s.review_detail_state == "open" || s.review_detail_state == "closed" {
        let act = if s.review_detail_state == "open" { "close" } else { "reopen" };
        let label = if s.review_detail_state == "open" { "Close pull request" } else { "Reopen pull request" };
        panel = panel.child(
            row().key("cr-detail-menu-close")
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.cr_detail_menu_open = false;
                    let parts: Vec<&str> = sel.splitn(3, ':').collect();
                    if parts.len() == 3 {
                        if let Ok(num) = parts[2].parse::<i64>() {
                            crate::commands::send(crate::commands::ShellCommand::ReviewAction(parts[0].to_string(), parts[1].to_string(), num, act.into(), "pullRequest".into(), "merge".into()));
                        }
                    }
                }),
        );
    }
    rune_kit::popover::anchored(k, panel, "cr-detail-more-btn", rune_kit::Placement::BottomEnd, 4.0)
}

fn cr_more_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream GitHubInboxFilterBar "More" menu: Refresh, then Clear filters when active.
    if !s.cr_more_menu_open {
        return el().key("cr-more-menu-none");
    }
    let mut panel = col().key("cr-more-menu")
        .w(176.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            row().key("cr-more-refresh")
                .role("button")
                .label("Refresh".to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text("Refresh").font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.cr_more_menu_open = false;
                    crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                }),
        );
    if s.cr_filter_state != "open" {
        panel = panel.child(
            row().key("cr-more-clear")
                .role("button")
                .label("Clear filters".to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text("Clear filters").font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.cr_filter_state = "open".into();
                    s.cr_more_menu_open = false;
                }),
        );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "cr-more-btn",
        rune_kit::Placement::BottomEnd,
        4.0,
    )
}

fn cr_filter_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream GitHubInboxFilterBar filter menu: Status radios, then Clear filters
    // when any filter is active. (Projects/Labels/Involvement submenus pending.)
    if !s.cr_filter_menu_open {
        return el().key("cr-filter-menu-none");
    }
    let mut panel = col().key("cr-filter-menu")
        .w(192.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            el().key("cr-filter-label").px(10.0).py(3.0).child(
                text("Status").font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        );
    for (value, label) in [("open", "Open"), ("closed", "Closed"), ("merged", "Merged")] {
        let active = s.cr_filter_state == value;
        let v = value.to_string();
        panel = panel.child(
            row().key(format!("cr-filter-{value}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(el().key(format!("cr-filter-spacer-{value}")).w(14.0).child(
                    if active {
                        text("✓").font(type_::LABEL).color(k.c.text_base)
                    } else {
                        text("").font(type_::LABEL).color(k.c.text_base)
                    },
                ))
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.cr_filter_state = v.clone();
                    s.cr_filter_menu_open = false;
                }),
        );
    }
    if s.cr_filter_state != "open" {
        panel = panel
            .child(el().key("cr-filter-sep").h(1.0).w_full().fill(k.c.border_base))
            .child(
                row().key("cr-filter-clear")
                    .role("button")
                    .label("Clear filters".to_string())
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .radius(6.0)
                    .child(text("Clear filters").font(type_::LABEL).color(k.c.text_base))
                    .on_press(|s: &mut ShellState| {
                        s.cr_filter_state = "open".into();
                        s.cr_filter_menu_open = false;
                    }),
            );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "cr-filter-btn",
        rune_kit::Placement::BottomEnd,
        4.0,
    )
}

fn cr_sort_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream GitHubInboxFilterBar sort menu: min-w-44, group "Sort by",
    // radios Newest / Recently updated.
    if !s.cr_sort_menu_open {
        return el().key("cr-sort-menu-none");
    }
    let mut panel = col().key("cr-sort-menu")
        .w(176.0)
        .py(6.0)
        .gap(2.0)
        .px(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .child(
            el().key("cr-sort-label").px(10.0).py(3.0).child(
                text("Sort by").font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        );
    for (value, label) in [("newest", "Newest"), ("updated", "Recently updated")] {
        let active = s.review_sort == value;
        let v = value.to_string();
        panel = panel.child(
            row().key(format!("cr-sort-{value}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(el().key(format!("cr-sort-spacer-{value}")).w(14.0).child(
                    if active {
                        text("✓").font(type_::LABEL).color(k.c.text_base)
                    } else {
                        text("").font(type_::LABEL).color(k.c.text_base)
                    },
                ))
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.review_sort = v.clone();
                    s.cr_sort_menu_open = false;
                }),
        );
    }
    rune_kit::popover::anchored(
        k,
        panel,
        "cr-sort-btn",
        rune_kit::Placement::BottomEnd,
        4.0,
    )
}

pub(crate) fn format_minor_price(amount_minor: i64, currency: &str) -> String {
    let sym = match currency {
        "USD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        _ => "",
    };
    let major = amount_minor / 100;
    let minor = (amount_minor % 100).abs();
    let num = if minor == 0 {
        format!("{major}")
    } else {
        format!("{major}.{minor:02}")
    };
    if sym.is_empty() {
        format!("{num} {currency}")
    } else {
        format!("{sym}{num}")
    }
}

fn settings_alto_body(s: &ShellState, k: &Kit) -> El {
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    let signed_in = !s.account_state.is_empty() && s.account_state != "signed-out";
    let mut plan_rows: Vec<El> = vec![
        settings_caption(
            "Everything on this computer stays free. Alto adds Remote, Synara Design, and Pro features so your agents can reach you anywhere.",
            k,
        ),
    ];

    if s.billing_status == "loading" {
        plan_rows.push(settings_row("Plans", "Loading plans…", k));
    } else if !s.billing_plans.is_empty() {
        for plan in &s.billing_plans {
            let interval = plan.interval.clone();
            let title = if interval == "year" { "Annual" } else { "Monthly" };
            let suffix = if interval == "year" { "/ year" } else { "/ month" };
            let price = format!("{} {suffix} · Billed by Polar", format_minor_price(plan.amount_minor, &plan.currency));
            let interval_click = interval.clone();
            plan_rows.push(
                row().key(format!("sb-alto-plan-{interval}"))
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(8.0)
                    .items_center()
                    .child(
                        col().key(format!("sb-alto-plan-{interval}-txt"))
                            .grow(1.0)
                            .gap(2.0)
                            .child(text(title.to_string()).font(type_::LABEL).color(k.c.text_base))
                            .child(text(price).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                    )
                    .child(
                        el().key(format!("sb-alto-sub-{interval}"))
                            .role("button")
                            .label(format!("Subscribe {title}"))
                            .px(12.0)
                            .py(5.0)
                            .radius(8.0)
                            .fill(k.c.text_base)
                            .child(
                                text(if s.billing_busy { "Opening…" } else { "Subscribe" }.to_string())
                                    .font(type_::LABEL)
                                    .color(k.c.bg_base),
                            )
                            .on_press(move |_s: &mut ShellState| {
                                crate::commands::send(crate::commands::ShellCommand::BillingCheckout(interval_click.clone()));
                            }),
                    )
                    .into(),
            );
        }
    } else {
        for (interval, title, desc) in [
            ("month", "Monthly", "$20 / month · Billed by Polar"),
            ("year", "Annual", "$16 / month · Save 20%"),
        ] {
            let interval_click = interval.to_string();
            plan_rows.push(
                row().key(format!("sb-alto-plan-{interval}"))
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(8.0)
                    .items_center()
                    .child(
                        col().key(format!("sb-alto-plan-{interval}-txt"))
                            .grow(1.0)
                            .gap(2.0)
                            .child(text(title.to_string()).font(type_::LABEL).color(k.c.text_base))
                            .child(text(desc.to_string()).font(type_::MONO_CAPTION).color(k.c.text_muted)),
                    )
                    .child(
                        el().key(format!("sb-alto-sub-{interval}"))
                            .role("button")
                            .label(format!("Subscribe {title}"))
                            .px(12.0)
                            .py(5.0)
                            .radius(8.0)
                            .fill(k.c.layer_02)
                            .border(1.0, k.c.border_base)
                            .child(
                                text(if s.billing_busy { "Opening…" } else { "Subscribe" }.to_string())
                                    .font(type_::LABEL)
                                    .color(k.c.text_base),
                            )
                            .on_press(move |_s: &mut ShellState| {
                                crate::commands::send(crate::commands::ShellCommand::BillingCheckout(interval_click.clone()));
                            }),
                    )
                    .into(),
            );
        }
    }

    if !s.billing_error.is_empty() {
        plan_rows.push(settings_row("Status", &s.billing_error, k));
    }

    let cta_row: El = if s.billing_access == "granted" {
        let status_copy = if s.billing_valid_until.is_empty() {
            "Synara Alto (Pro) is active".to_string()
        } else if s.billing_cancel_at_period_end {
            format!("Cancels on {}", s.billing_valid_until)
        } else {
            format!("Active · Renews {}", s.billing_valid_until)
        };
        row().key("sb-alto-cta-row")
            .w_full()
            .px(12.0)
            .py(10.0)
            .items_center()
            .child(text(status_copy).font(type_::LABEL).color(k.c.text_base))
            .child(el().key("sb-alto-spacer").grow(1.0))
            .child(
                el().key("sb-alto-manage-btn")
                    .role("button")
                    .label("Manage billing")
                    .px(12.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(k.c.text_base)
                    .child(text("Manage billing").font(type_::LABEL).color(k.c.bg_base))
                    .on_press(|_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::BillingPortal);
                    }),
            )
            .into()
    } else if !signed_in {
        row().key("sb-alto-cta-row")
            .w_full()
            .px(12.0)
            .py(10.0)
            .gap(8.0)
            .items_center()
            .child(text("Sign in to subscribe").font(type_::LABEL).color(k.c.text_base))
            .child(el().key("sb-alto-spacer").grow(1.0))
            .child(
                el().key("sb-alto-refresh-btn")
                    .role("button")
                    .label("Refresh")
                    .px(10.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(k.c.layer_02)
                    .child(text("Refresh").font(type_::LABEL).color(k.c.text_muted))
                    .on_press(|_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                    }),
            )
            .child(
                el().key("sb-alto-signin-btn")
                    .role("button")
                    .label("Sign in")
                    .px(12.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(k.c.text_base)
                    .child(text("Sign in").font(type_::LABEL).color(k.c.bg_base))
                    .on_press(|s: &mut ShellState| {
                        s.account_popover_open = true;
                    }),
            )
            .into()
    } else {
        row().key("sb-alto-cta-row")
            .w_full()
            .px(12.0)
            .py(10.0)
            .gap(8.0)
            .items_center()
            .child(
                text(if s.billing_status == "loaded" && !s.billing_available {
                    "Billing is not configured on this server"
                } else {
                    "Check live subscription status"
                })
                .font(type_::LABEL)
                .color(k.c.text_base),
            )
            .child(el().key("sb-alto-spacer").grow(1.0))
            .child(
                el().key("sb-alto-refresh-btn")
                    .role("button")
                    .label("Refresh status")
                    .px(12.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(k.c.text_base)
                    .child(text("Refresh").font(type_::LABEL).color(k.c.bg_base))
                    .on_press(|_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                    }),
            )
            .into()
    };

    col().key("sb-alto")
        .gap(8.0)
        .child(set_subhead("Synara Alto (Pro)", k))
        .child(set_card("sb-alto-intro", k, density_scale, plan_rows))
        .child(set_card("sb-alto-features", k, density_scale, vec![
            settings_row("Synara Design", "Visual canvas & design pages beside your chat", k),
            settings_row("Remote & Devices", "Control agents from any computer or phone", k),
            settings_row("Hubs", "Coordinated multi-repo workspaces", k),
        ]))
        .child(set_card("sb-alto-action", k, density_scale, vec![cta_row]))
        .into()
}

fn sidebar_surface_menu_overlay(s: &ShellState, k: &Kit) -> El {
    if !s.sidebar_surface_menu_open {
        return el().key("sidebar-surface-menu-none");
    }
    let item = |key: &str, title: &str, desc: &str, active: bool| {
        row().key(key)
            .role("button")
            .label(title.to_string())
            .w_full()
            .px(10.0)
            .py(7.0)
            .gap(8.0)
            .radius(8.0)
            .items_center()
            .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
            .hover_fill(k.c.layer_02)
            .child(
                col().key(format!("{key}-copy"))
                    .grow(1.0)
                    .gap(2.0)
                    .child(text(title.to_string()).font(rune::TextStyle::new(13.5, 500.0)).color(k.c.text_base))
                    .child(text(desc.to_string()).font(rune::TextStyle::new(11.5, 400.0)).color(k.c.text_muted)),
            )
            .child(if active {
                text("\u{2713}".to_string()).font(type_::LABEL).color(k.c.text_base)
            } else {
                el().key(format!("{key}-chk-empty")).w(10.0)
            })
    };
    let panel = motion::popover_motion(
        col().key("sidebar-surface-menu")
            .w(248.0)
            .px(5.0)
            .py(5.0)
            .gap(2.0)
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    )
        .child(
            item("ssm-synara", "Synara", "Build, debug, ship", s.surface == "chat")
                .on_press(|s: &mut ShellState| {
                    s.surface = "chat".into();
                    s.sidebar_surface_menu_open = false;
                }),
        )
        .child(
            item("ssm-hubs", "Hubs", "Coordinated across repos", s.surface == "hubs")
                .on_press(|s: &mut ShellState| {
                    s.surface = "hubs".into();
                    s.sidebar_surface_menu_open = false;
                }),
        )
        .child(el().key("ssm-div").w_full().h(1.0).fill(k.c.border_base))
        .child(
            item("ssm-alto", "Synara Alto (Pro)", "Design, Remote & Pro plan", s.surface == "settings" && s.settings_section == "alto")
                .on_press(|s: &mut ShellState| {
                    s.surface = "settings".into();
                    s.settings_section = "alto".into();
                    s.sidebar_surface_menu_open = false;
                    crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                }),
        );
    rune_kit::popover::anchored(
        k,
        panel,
        "sh-surface-btn",
        rune_kit::Placement::BottomStart,
        6.0,
    )
}

fn more_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream AppRailMoreMenu: side right of the rail "…" button, 256px panel —
    // Hubs (studio) row, "Spaces in the rail" checkboxes, "Projects in the rail"
    // checkboxes, Customize.
    if !s.more_menu_open {
        return el().key("more-menu-none");
    }
    let mut panel = motion::popover_motion(
        col().key("more-menu")
            .w(256.0)
            .py(6.0)
            .gap(2.0)
            .px(4.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    )
        .child(
            row().key("more-plugins")
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("Plugins & Skills".to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.more_menu_open = false;
                    s.sidebar_mode = "home".into();
                    s.plugins_provider_filter = plugin_library_preferred_provider(s);
                    s.surface = "plugins".into();
                    crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                }),
        )
        .child(
            row().key("more-hubs")
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("Hubs".to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.more_menu_open = false;
                    s.sidebar_mode = "home".into();
                    s.surface = "hubs".into();
                }),
        )
        .child(el().key("more-sep-1").h(1.0).w_full().fill(k.c.border_base))
        .child(
            el().key("more-spaces-label").px(10.0).py(3.0).child(
                text("Spaces in the rail").font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        )
        .children(if s.spaces.is_empty() {
            vec![el().key("more-no-spaces").px(10.0).py(3.0).child(
                text("No spaces yet").font(type_::LABEL).color(k.c.text_faint),
            ).into()]
        } else {
            s.spaces.iter().map(|(sid, sname)| {
                let key = format!("space:{sid}");
                row().key(format!("more-space-{sid}"))
                    .role("button")
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .radius(6.0)
                    .child(text(sname.clone()).font(type_::LABEL).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| {
                        if let Some(pos) = s.rail_pins.iter().position(|x| *x == key) {
                            s.rail_pins.remove(pos);
                        } else {
                            s.rail_pins.push(key.clone());
                        }
                    })
                    .into()
            }).collect::<Vec<El>>()
        })
        .child(el().key("more-sep-2").h(1.0).w_full().fill(k.c.border_base))
        .child(
            el().key("more-projects-label").px(10.0).py(3.0).child(
                text("Projects in the rail").font(type_::MONO_CAPTION).color(k.c.text_faint),
            ),
        );
    if s.projects.is_empty() {
        panel = panel.child(
            el().key("more-no-projects").px(10.0).py(3.0).child(
                text("No projects yet").font(type_::LABEL).color(k.c.text_faint),
            ),
        );
    }
    for p in &s.projects {
        let key = format!("project:{}", p.id);
        let label = p.name.clone();
        panel = panel.child(
            row().key(format!("more-pin-{}", p.id))
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(text(label).font(type_::LABEL).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    if let Some(pos) = s.rail_pins.iter().position(|x| *x == key) {
                        s.rail_pins.remove(pos);
                    } else {
                        s.rail_pins.push(key.clone());
                    }
                }),
        );
    }
    panel = panel
        .child(el().key("more-sep-3").h(1.0).w_full().fill(k.c.border_base))
        .child(
            row().key("more-customize")
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text("Customize…".to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.more_menu_open = false;
                }),
        );
    rune_kit::popover::anchored(
        k,
        panel,
        "rail-8",
        rune_kit::Placement::RightStart,
        4.0,
    )
}

fn extras_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream composer "+" extras panel: files, window capture, goal, mode rows, fast toggle.
    if !s.extras_menu_open {
        return el().key("extras-menu-none");
    }
    let mut panel = motion::popover_motion(
        col().key("extras-menu")
            .w(268.0)
            .py(4.0)
            .px(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    );
    fn menu_row(key: &str, icon: &'static rune::Icon, label: &str, k: &Kit, trailing: &str) -> El {
        motion::interactive_row(
            row().key(format!("extras-{key}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .gap(8.0)
                .items_center()
                .child(rune::icon(icon, 13.0).color(k.c.text_muted))
                .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base)),
            k.c.layer_02,
        )
            .child(el().key(format!("extras-spacer-{key}")).grow(1.0))
            .child(text(trailing.to_string()).font(type_::LABEL).color(k.c.text_muted))
    }
    if s.extras_view == "windows" {
        panel = panel.child(
            menu_row("back", &rune_theme_opencode::icons::CHEVRON_DOWN, "Back", k, "")
                .on_press(|s: &mut ShellState| {
                    s.extras_view = "main".to_string();
                }),
        );
        panel = panel.child(
            el().key("extras-win-sep").w_full().h(1.0).my(3.0).fill(k.c.border_base),
        );
        panel = panel.child(
            menu_row("win-choose", &rune_theme_opencode::icons::WORKSPACE, "Choose a window\u{2026}", k, "")
                .on_press(|s: &mut ShellState| {
                    s.extras_menu_open = false;
                    s.extras_view = "main".to_string();
                    crate::commands::send(crate::commands::ShellCommand::CaptureWindow);
                }),
        );
        panel = panel.child(
            el().key("extras-win-caption").px(8.0).py(5.0).child(
                text("Click the window you want to capture; it is attached to the composer.".to_string())
                    .w(200.0)
                    .wrap()
                    .font(type_::MONO_CAPTION)
                    .color(k.c.text_faint),
            ),
        );
        return rune_kit::popover::anchored(k, panel, "composer-plus", rune_kit::Placement::TopStart, 4.0);
    }
    fn menu_hint_row(key: &str, icon: &'static rune::Icon, label: &str, hint: &str, k: &Kit) -> El {
        row().key(format!("extras-{key}"))
            .role("button")
            .label(label.to_string())
            .w_full()
            .px(8.0)
            .py(5.0)
            .radius(6.0)
            .gap(8.0)
            .items_center()
            .child(rune::icon(icon, 13.0).color(k.c.text_muted))
            .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
            .child(el().key(format!("extras-hint-sp-{key}")).grow(1.0))
            .child(text(hint.to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint))
    }
    panel = panel.child(
        text("Add".to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint),
    );
    panel = panel.child(
        menu_hint_row("paste-img", &rune_theme_opencode::icons::FILE_DOCUMENT, "Paste image", platform_shortcut_label("⌘V", "Ctrl+V"), k)
            .on_press(|s: &mut ShellState| {
                s.extras_menu_open = false;
                crate::commands::send(crate::commands::ShellCommand::PasteClipboardImage);
            }),
    );
    panel = panel.child(
        menu_hint_row("files", &rune_theme_opencode::icons::FILE_DOCUMENT, "Files and folders", "", k)
            .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
                s.extras_menu_open = false;
                let options = rune::FileDialogOptions::default();
                tx.open_files(options, |s: &mut ShellState, result, _| {
                    if let Ok(Some(paths)) = result {
                        for p in paths {
                            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string());
                            if !s.attachments.contains(&name) {
                                s.attachments.push(name);
                            }
                        }
                    }
                });
            }),
    );
    panel = panel.child(
        menu_hint_row("attach-window", &rune_theme_opencode::icons::WORKSPACE, "Attach a window", "Capture", k)
            .on_press(|s: &mut ShellState| {
                s.extras_view = "windows".to_string();
            }),
    );
    panel = panel.child(
        menu_hint_row("goal", &rune_theme_opencode::icons::DOT_GRID, "Goal", "Set a goal to keep pursuing", k)
            .on_press(|s: &mut ShellState| {
                if s.prompt.text.is_empty() {
                    s.prompt = rune::TextEdit::new("/goal ");
                } else if !s.prompt.text.starts_with("/goal") {
                    s.prompt = rune::TextEdit::new(format!("/goal {}", s.prompt.text));
                }
                s.extras_menu_open = false;
            }),
    );
    let plan_on = s.interaction_mode == "plan";
    let debug_on = s.interaction_mode == "debug";
    panel = panel.child(
        menu_hint_row("plan", &rune_theme_opencode::icons::FILE_DOCUMENT, "Plan mode", if plan_on { "Turn plan mode off" } else { "Turn plan mode on" }, k)
            .on_press(|s: &mut ShellState| {
                s.interaction_mode = if s.interaction_mode == "plan" { "default".into() } else { "plan".into() };
                s.extras_menu_open = false;
            }),
    );
    panel = panel.child(
        menu_hint_row("debug", &rune_theme_opencode::icons::OUTLINE_DOTS, "Debug mode", if debug_on { "Turn debug mode off" } else { "Turn debug mode on" }, k)
            .on_press(|s: &mut ShellState| {
                s.interaction_mode = if s.interaction_mode == "debug" { "default".into() } else { "debug".into() };
                s.extras_menu_open = false;
            }),
    );
    rune_kit::popover::anchored(
        k,
        panel,
        "composer-plus",
        rune_kit::Placement::TopStart,
        4.0,
    )
}

fn rename_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream rename dialog: centered card with the title input and Save/Cancel.
    let Some(tid) = s.rename_thread.clone() else {
        return el().key("rename-none").w(0.0).h(0.0).into();
    };
    let card = motion::dialog_pop_motion(
        col().key("rename-card")
            .w(400.0)
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(16.0)
            .py(16.0)
            .gap(12.0),
    )
        .child(
            text("Rename thread".to_string()).font(type_::TITLE).color(k.c.text_base),
        )
        .child(
            row().key("rename-input-row")
                .w_full()
                .px(8.0)
                .py(6.0)
                .radius(7.0)
                .border(1.0, k.c.border_base)
                .child(
                    rune::text_input(&s.rename_input, rune::TextStyle::new(13.0, 400.0))
                        .key("rename-input")
                        .grow(1.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("Thread title", k.c.text_muted)
                        .autofocus()
                        .on_edit(|s: &mut ShellState| &mut s.rename_input)
                        .on_submit({
                            let tid = tid.clone();
                            move |s: &mut ShellState, _tx| {
                                let title = s.rename_input.text.clone();
                                if !title.trim().is_empty() {
                                    crate::commands::send(crate::commands::ShellCommand::RenameThread(tid.clone(), title.clone()));
                                    if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid) {
                                        t.title = title;
                                    }
                                }
                                s.rename_thread = None;
                            }
                        }),
                ),
        )
        .child(
            row().key("rename-buttons")
                .w_full()
                .gap(8.0)
                .child(el().key("rename-spacer").grow(1.0))
                .child(
                    el().key("rename-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(6.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .child(text("Cancel".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.rename_thread = None;
                        }),
                )
                .child(
                    el().key("rename-save")
                        .role("button")
                        .label("Save")
                        .px(12.0)
                        .py(6.0)
                        .radius(7.0)
                        .fill(k.c.text_accent)
                        .child(text("Save".to_string()).font(type_::LABEL).color(crate::theme::c("#ffffff")))
                        .on_press(move |s: &mut ShellState| {
                            let title = s.rename_input.text.clone();
                            if !title.trim().is_empty() {
                                crate::commands::send(crate::commands::ShellCommand::RenameThread(tid.clone(), title.clone()));
                                if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid) {
                                    t.title = title;
                                }
                            }
                            s.rename_thread = None;
                        }),
                ),
        );
    el().key("rename-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            el().key("rename-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(crate::theme::c("#000000").alpha(0.4))
                .on_press(|s: &mut ShellState| {
                    s.rename_thread = None;
                }),
        )
        .child(card)
        .into()
}

fn thread_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream thread-row context menu: pin, copy id, archive. Positioned at the
    // secondary-press point; a backdrop press dismisses.
    let Some((tid, x, y)) = s.thread_menu.clone() else {
        return el().key("thread-menu-none");
    };
    let pinned = s.threads.iter().find(|t| t.id == tid).map(|t| t.pinned).unwrap_or(false);
    let mut panel = col().key("thread-menu")
        .w(200.0)
        .py(4.0)
        .px(4.0)
        .gap(1.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .pin(Some(x), Some(y), None, None);
    // upstream row: leading 12px icon + label; destructive rows red.
    fn tmenu_row2(key: &str, icon: &'static rune::Icon, label: &str, destructive: bool, k: &Kit) -> El {
        row().key(format!("tm-{key}"))
            .role("button")
            .label(label.to_string())
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(8.0)
            .radius(6.0)
            .items_center()
            .child(rune::icon(icon, 12.0).color(if destructive { crate::theme::c("#e5484d") } else { k.c.text_muted }))
            .child(text(label.to_string()).font(type_::LABEL).color(if destructive { crate::theme::c("#e5484d") } else { k.c.text_base }))
    }
    fn tmenu_sep(key: &str, k: &Kit) -> El {
        el().key(format!("tm-sep-{key}")).h(1.0).w_full().my(3.0).fill(k.c.border_base).into()
    }
    let tid_ren = tid.clone();
    let ren_title = s.threads.iter().find(|t| t.id == tid).map(|t| t.title.clone()).unwrap_or_default();
    panel = panel.child(
        tmenu_row2("rename", &crate::central_icons::CI_PENCIL, "Rename", false, k)
            .on_press(move |s: &mut ShellState| {
                s.rename_input = TextEdit::new(&ren_title);
                s.rename_thread = Some(tid_ren.clone());
                s.thread_menu = None;
            }),
    );
    let tid_pin = tid.clone();
    panel = panel.child(
        tmenu_row2("pin", &crate::central_icons::CI_PIN, if pinned { "Unpin" } else { "Pin" }, false, k)
            .on_press(move |s: &mut ShellState| {
                if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid_pin) {
                    t.pinned = !t.pinned;
                    crate::commands::send(crate::commands::ShellCommand::PinThread(tid_pin.clone(), t.pinned));
                }
                s.thread_menu = None;
            }),
    );
    let tid_unread = tid.clone();
    panel = panel.child(
        tmenu_row2("mark-unread", &rune_theme_opencode::icons::EYE, "Mark unread", false, k)
            .on_press(move |s: &mut ShellState| {
                if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid_unread) {
                    t.turn_status = "completed".into();
                }
                s.thread_menu = None;
            }),
    );
    panel = panel.child(tmenu_sep("copy", k));
    let tid_copy = tid.clone();
    panel = panel.child(
        tmenu_row2("copy-id", &rune_theme_opencode::icons::COPY, "Copy thread ID", false, k)
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                tx.copy(tid_copy.clone());
                s.thread_menu = None;
            }),
    );
    panel = panel.child(tmenu_sep("act", k));
    let tid_arch = tid.clone();
    panel = panel.child(
        tmenu_row2("archive", &crate::central_icons::CI_ARCHIVE, "Archive", false, k)
            .on_press(move |s: &mut ShellState| {
                crate::commands::send(crate::commands::ShellCommand::ArchiveThread(tid_arch.clone()));
                s.threads.retain(|t| t.id != tid_arch);
                s.thread_menu = None;
            }),
    );
    let tid_del = tid.clone();
    let confirming = s.thread_menu_delete_confirm.as_deref() == Some(tid.as_str());
    panel = panel.child(
        tmenu_row2("delete", &crate::central_icons::CI_TRASH_CAN_SIMPLE, if confirming { "Confirm delete" } else { "Delete" }, true, k)
            .on_press(move |s: &mut ShellState| {
                if s.thread_menu_delete_confirm.as_deref() == Some(tid_del.as_str()) {
                    crate::commands::send(crate::commands::ShellCommand::DeleteThread(tid_del.clone()));
                    s.threads.retain(|t| t.id != tid_del);
                    s.thread_menu_delete_confirm = None;
                    s.thread_menu = None;
                } else {
                    s.thread_menu_delete_confirm = Some(tid_del.clone());
                }
            }),
    );
    el().key("thread-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| {
            s.thread_menu = None;
        })
        .child(panel)
        .into()
}

fn default_account_menu_overlay(s: &ShellState, k: &Kit) -> El {
    if !s.default_account_menu_open {
        return el().key("default-account-menu-none");
    }
    let options = new_chat_account_options(s);
    let mut panel = motion::popover_motion(
        col().key("default-account-menu")
            .w(220.0)
            .max_h(320.0)
            .scroll(rune::ScrollSpec::default())
            .py(4.0)
            .px(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    );
    for account in options.iter() {
        let label = new_chat_account_label(account, options.as_slice());
        let provider = account.provider.clone();
        let instance_id = account.instance_id.clone();
        let key_id = account
            .instance_id
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '-' })
            .collect::<String>();
        let icon_key = match account.provider.as_str() {
            "claudeAgent" => "claude",
            other => other,
        };
        panel = panel.child(
            row().key(format!("default-account-option-{key_id}"))
                .role("button")
                .label(&label)
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .gap(8.0)
                .hover_fill(k.c.layer_02)
                .child(if let Some(icon) = crate::provider_icons::named(icon_key) {
                    rune::icon(icon, 14.0).color(k.c.text_muted).into()
                } else {
                    el().key(format!("default-account-option-icon-none-{key_id}")).w(14.0).into()
                })
                .child(
                    el().key(format!("default-account-option-label-{key_id}"))
                        .grow(1.0)
                        .min_w(0.0)
                        .child(text(label.clone()).font(type_::LABEL).color(k.c.text_base).truncate()),
                )
                .on_press(move |s: &mut ShellState| {
                    set_default_new_chat_account(s, &provider, &instance_id);
                    s.default_account_menu_open = false;
                }),
        );
    }
    let menu = rune_kit::popover::anchored(
        k,
        panel,
        "default-account-select",
        rune_kit::Placement::BottomEnd,
        4.0,
    );
    el().key("default-account-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| {
            s.default_account_menu_open = false;
        })
        .child(menu)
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
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(
                    col().key(format!("runtime-text-{mode}"))
                        .grow(1.0)
                        .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                        .child(text(desc.to_string()).font(type_::MONO_CAPTION).color(k.c.text_faint)),
                )
                .child(if selected {
                    text("\u{2713}".to_string()).font(type_::LABEL).color(k.c.text_base)
                } else {
                    text("".to_string()).font(type_::LABEL).color(k.c.text_base)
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

pub(crate) fn sidebar_palette_is_browse_query(value: &str) -> bool {
    let value = value.trim_start();
    let windows_drive = value.len() >= 3
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[1] == b':'
        && matches!(value.as_bytes()[2], b'/' | b'\\');
    let windows_unc = value.starts_with("\\\\");
    value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with(".\\")
        || value.starts_with("..\\")
        || value.starts_with('/')
        || value.starts_with("~/")
        || (cfg!(target_os = "windows") && (value.starts_with("~\\") || windows_drive || windows_unc))
}

fn palette_preferred_separator(value: &str) -> char {
    if value.starts_with('/') && !value.contains('\\') {
        '/'
    } else {
        '\\'
    }
}

fn palette_last_separator(value: &str) -> Option<usize> {
    value
        .char_indices()
        .rev()
        .find(|(_, ch)| *ch == '/' || *ch == '\\')
        .map(|(index, _)| index)
}

fn palette_has_trailing_separator(value: &str) -> bool {
    value.ends_with('/') || value.ends_with('\\')
}

fn palette_trim_trailing_separators(value: &str) -> String {
    let trimmed = value.trim_end_matches(['/', '\\']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        return format!("{trimmed}\\");
    }
    if trimmed.is_empty() {
        value.to_string()
    } else {
        trimmed.to_string()
    }
}

fn sidebar_palette_browse_leaf(value: &str) -> String {
    if palette_has_trailing_separator(value) {
        return String::new();
    }
    match palette_last_separator(value) {
        Some(index) => value[index + 1..].to_string(),
        None => value.to_string(),
    }
}

fn sidebar_palette_browse_parent(value: &str) -> Option<String> {
    let trimmed = palette_trim_trailing_separators(value.trim());
    if trimmed == "/" || trimmed == "\\" || (trimmed.len() == 3 && trimmed.as_bytes()[1] == b':') {
        return None;
    }
    let index = palette_last_separator(&trimmed)?;
    if index == 2 && trimmed.as_bytes()[1] == b':' {
        return Some(format!("{}\\", &trimmed[..2]));
    }
    if index == 0 {
        return Some(trimmed[..1].to_string());
    }
    Some(trimmed[..=index].to_string())
}

fn sidebar_palette_can_browse_up(value: &str) -> bool {
    palette_has_trailing_separator(value.trim()) && sidebar_palette_browse_parent(value.trim()).is_some()
}

fn sidebar_palette_normalize_project_path(value: &str) -> String {
    palette_trim_trailing_separators(value.trim())
}

static PALETTE_SYSTEM_ICON: rune::Icon = rune::Icon {
    name: "palette-system",
    view: 24.0,
    body: r#"<g><rect x="4.75" y="5.25" width="14.5" height="10.5" rx="1.75" stroke="currentColor" stroke-width="1.5"/><path d="M3.25 18.75H20.75" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></g>"#,
};
static PALETTE_SUN_ICON: rune::Icon = rune::Icon {
    name: "palette-sun",
    view: 24.0,
    body: r#"<g><circle cx="12" cy="12" r="4" stroke="currentColor" stroke-width="1.5"/><path d="M12 3.25V5M12 19V20.75M3.25 12H5M19 12H20.75M5.8 5.8L7.05 7.05M16.95 16.95L18.2 18.2M18.2 5.8L16.95 7.05M7.05 16.95L5.8 18.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></g>"#,
};
static PALETTE_MOON_ICON: rune::Icon = rune::Icon {
    name: "palette-moon",
    view: 24.0,
    body: r#"<path d="M15.6 3.9A8.7 8.7 0 1 0 20.1 15.6A7.2 7.2 0 0 1 15.6 3.9Z" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/>"#,
};

fn palette_query_tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|token| !token.is_empty())
        .collect()
}

fn palette_has_exact_token(query: &str, wanted: &str) -> bool {
    palette_query_tokens(query).iter().any(|token| token == wanted)
}

fn palette_has_token_prefix_of(query: &str, keyword: &str) -> bool {
    palette_query_tokens(query)
        .iter()
        .any(|token| token.len() >= 2 && keyword.starts_with(token))
}

fn palette_theme_command_modes(query: &str, resolved_dark: bool) -> Vec<&'static str> {
    let normalized = query.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Vec::new();
    }
    if ["system", "auto", "automatic", "os"]
        .iter()
        .any(|token| palette_has_exact_token(&normalized, token))
    {
        return vec!["system"];
    }
    if palette_has_exact_token(&normalized, "light") {
        return vec!["light", "system"];
    }
    if palette_has_exact_token(&normalized, "dark") {
        return vec!["dark", "system"];
    }
    if palette_has_token_prefix_of(&normalized, "theme")
        || palette_has_token_prefix_of(&normalized, "appearance")
    {
        return vec![if resolved_dark { "light" } else { "dark" }, "system"];
    }
    Vec::new()
}

fn palette_theme_command_title(mode: &str) -> String {
    format!("Switch to {mode} theme")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SidebarPaletteTarget {
    BrowseUp,
    Folder(String),
    Action(&'static str),
    Settings(&'static SettingsSearchEntry),
    ThemeMode(&'static str),
    Thread(String),
    Project(String),
}

#[derive(Clone, Debug)]
struct SidebarPaletteRow {
    target: SidebarPaletteTarget,
    group: &'static str,
    title: String,
    meta: String,
    snippet: Option<String>,
    score: i32,
    recency: String,
}

fn palette_normalize(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn palette_score_text(label: &str, query: &str, exact: i32, prefix: i32, contains: i32) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let label = palette_normalize(label);
    if label == query {
        Some(exact)
    } else if label.starts_with(query) {
        Some(prefix)
    } else if label.contains(query) {
        Some(contains)
    } else {
        None
    }
}

fn palette_tokens_match(query: &str, fields: &[String]) -> bool {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    tokens.len() > 1
        && tokens
            .iter()
            .all(|token| fields.iter().any(|field| field.contains(token)))
}

fn palette_snippet(text: &str, query: &str) -> Option<String> {
    let display = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if display.is_empty() {
        return None;
    }
    let lower = display.to_ascii_lowercase();
    let start = lower.find(query).unwrap_or(0);
    let prefix_chars = display[..start.min(display.len())]
        .chars()
        .count()
        .saturating_sub(28);
    let byte_start = display
        .char_indices()
        .map(|(index, _)| index)
        .nth(prefix_chars)
        .unwrap_or(0);
    let mut snippet: String = display[byte_start..].chars().take(88).collect();
    if byte_start > 0 {
        snippet = format!("…{snippet}");
    }
    if display[byte_start..].chars().count() > 88 {
        snippet.push('…');
    }
    Some(snippet)
}

struct SidebarPaletteActionDef {
    id: &'static str,
    label: &'static str,
    description: &'static str,
    keywords: &'static [&'static str],
    shortcut_command: Option<&'static str>,
    group: &'static str,
}

fn sidebar_palette_actions() -> &'static [SidebarPaletteActionDef] {
    &[
        SidebarPaletteActionDef {
            id: "new-chat",
            label: "New chat",
            description: "Open the new chat landing screen.",
            keywords: &["chat", "new", "home"],
            shortcut_command: Some("chat.newChat"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "new-thread",
            label: "New thread",
            description: "Start a fresh thread in the current or most recently used project.",
            keywords: &["thread", "new", "project"],
            shortcut_command: Some("chat.new"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "add-project",
            label: "Add project",
            description: "Open a repository or folder in the sidebar.",
            keywords: &["folder", "repo", "repository", "open"],
            shortcut_command: Some("sidebar.addProject"),
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-inbox",
            label: "Go to Inbox",
            description: "Open Inbox.",
            keywords: &["Inbox", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-mates",
            label: "Go to Mates",
            description: "Open Mates.",
            keywords: &["Mates", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-tasks",
            label: "Go to Tasks",
            description: "Open Tasks.",
            keywords: &["Tasks", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "go-automations",
            label: "Go to Automations",
            description: "Open Automations.",
            keywords: &["Automations", "go", "navigate"],
            shortcut_command: None,
            group: "quick",
        },
        SidebarPaletteActionDef {
            id: "feedback",
            label: "Feedback Synara",
            description: "Send feedback or report an issue to the Synara team.",
            keywords: &["feedback", "bug", "issue", "problem", "report", "support", "synara"],
            shortcut_command: None,
            group: "settings",
        },
        SidebarPaletteActionDef {
            id: "settings",
            label: "Settings",
            description: "Open app settings.",
            keywords: &["preferences", "config"],
            shortcut_command: None,
            group: "settings",
        },
        SidebarPaletteActionDef {
            id: "usage-settings",
            label: "Usage settings",
            description: "Open provider usage and remaining credits.",
            keywords: &["usage", "limits", "credits", "quota", "providers"],
            shortcut_command: Some("settings.usage"),
            group: "settings",
        },
    ]
}

fn sidebar_palette_action_score(action: &SidebarPaletteActionDef, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let label = palette_normalize(action.label);
    let description = palette_normalize(action.description);
    let keywords: Vec<String> = action.keywords.iter().map(|keyword| palette_normalize(keyword)).collect();
    if label == query {
        return Some(140);
    }
    if label.starts_with(query) {
        return Some(120);
    }
    if keywords.iter().any(|keyword| keyword == query) {
        return Some(110);
    }
    if label.contains(query) {
        return Some(100);
    }
    if keywords.iter().any(|keyword| keyword.contains(query)) {
        return Some(90);
    }
    if description.contains(query) {
        return Some(70);
    }
    let mut fields = vec![label, description];
    fields.extend(keywords);
    if palette_tokens_match(query, &fields) {
        return Some(60);
    }
    None
}

fn sidebar_palette_shortcut_label(s: &ShellState, command: Option<&str>) -> String {
    let Some(command) = command else {
        return String::new();
    };
    crate::keybindings::label_for_command(&s.keybindings, command, &|_| true)
        .or_else(|| crate::keybindings::label_for_command(&s.default_keybindings, command, &|_| true))
        .unwrap_or_default()
}

fn feedback_categories() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("bug", "Bug", "I ran into a bug"),
        ("session", "Session", "I hit a session problem"),
        ("ui", "UI", "Something looked wrong"),
        ("performance", "Performance", "Synara felt slow"),
        ("idea", "Idea", "I have an idea"),
        ("other", "Other", "I have some feedback"),
    ]
}

fn open_feedback_dialog(s: &mut ShellState) {
    s.feedback_open = true;
    s.feedback_category = None;
    s.feedback_input = rune::TextEdit::default();
    s.feedback_details_height = 112.0;
    s.feedback_sending = false;
    s.feedback_focus_pending = true;
}

fn close_feedback_dialog(s: &mut ShellState) {
    if s.feedback_sending {
        return;
    }
    s.feedback_open = false;
    s.feedback_focus_pending = false;
}

fn cap_feedback_details(s: &mut ShellState) {
    if s.feedback_input.text.encode_utf16().count() <= 5_000 {
        return;
    }
    // Browser maxLength counts UTF-16 code units, so a surrogate pair consumes two.
    let mut units = 0usize;
    let capped: String = s
        .feedback_input
        .text
        .chars()
        .scan((), |_, ch| {
            let len = ch.len_utf16();
            if units + len <= 5_000 {
                units += len;
                Some(ch)
            } else {
                None
            }
        })
        .collect();
    s.feedback_input.amend_text(capped);
}

fn feedback_string(value: &str) -> serde_json::Value {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::json!(trimmed)
    }
}

fn feedback_model_value(model_selection: &serde_json::Value, key: &str) -> serde_json::Value {
    model_selection
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(feedback_string)
        .unwrap_or(serde_json::Value::Null)
}

fn build_feedback_diagnostics(s: &ShellState) -> serde_json::Value {
    let thread = s
        .selected_thread
        .as_deref()
        .and_then(|id| s.threads.iter().find(|thread| thread.id == id));
    let project = thread.and_then(|thread| {
        s.projects
            .iter()
            .find(|project| project.id == thread.project_id)
    });
    let model_selection = thread
        .map(|thread| &thread.model_selection)
        .unwrap_or(&serde_json::Value::Null);
    let provider = feedback_model_value(model_selection, "provider");
    let provider = if provider.is_null() {
        thread
            .map(|thread| feedback_string(&thread.provider))
            .unwrap_or(serde_json::Value::Null)
    } else {
        provider
    };
    let turn_status = thread
        .map(|thread| thread.turn_status.as_str())
        .unwrap_or("");
    let mut diagnostics = serde_json::json!({
        "provider": provider,
        "model": feedback_model_value(model_selection, "model"),
        "projectKind": project.map(|project| feedback_string(&project.kind)).unwrap_or(serde_json::Value::Null),
        "environmentMode": thread.map(|thread| feedback_string(&thread.env_mode)).unwrap_or(serde_json::Value::Null),
        "runtimeMode": feedback_model_value(model_selection, "runtimeMode"),
        "interactionMode": thread.map(|thread| feedback_string(&thread.interaction_mode)).unwrap_or(serde_json::Value::Null),
        "sessionStatus": thread.map(|thread| feedback_string(&thread.session_status)).unwrap_or(serde_json::Value::Null),
        "latestTurnState": feedback_string(turn_status),
        "messageCount": s.messages.len(),
        "activityCount": s.tools.len(),
        "hasPendingApproval": thread.map(|thread| thread.has_pending_approval).unwrap_or(false),
        "hasPendingUserInput": thread.map(|thread| thread.has_pending_user_input).unwrap_or(false),
        "hasThreadError": thread.map(|thread| thread.has_thread_error).unwrap_or(false),
        "appVersion": concat!(env!("CARGO_PKG_VERSION"), "+rune"),
        "submittedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "userAgent": concat!("SynaraRune/", env!("CARGO_PKG_VERSION")),
        "platform": std::env::consts::OS,
        "language": "en-US",
        "viewport": if s.window_viewport_size[0] > 0.0 && s.window_viewport_size[1] > 0.0 {
            format!("{}x{}", s.window_viewport_size[0].round() as u32, s.window_viewport_size[1].round() as u32)
        } else {
            "unknown".to_string()
        },
    });
    if diagnostics["runtimeMode"].is_null() {
        diagnostics["runtimeMode"] = thread
            .map(|thread| feedback_string(&thread.runtime_mode))
            .unwrap_or(serde_json::Value::Null);
    }
    diagnostics
}

fn feedback_diagnostic_string(diagnostics: &serde_json::Value, key: &str) -> Option<String> {
    diagnostics
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

fn format_feedback_summary(category: Option<&str>, diagnostics: &serde_json::Value) -> String {
    let category_row = category.and_then(|value| {
        feedback_categories()
            .iter()
            .find(|(candidate, _, _)| *candidate == value)
    });
    let lead = category_row
        .map(|(_, _, lead)| *lead)
        .unwrap_or("I have some feedback");
    let app_version = feedback_diagnostic_string(diagnostics, "appVersion").unwrap_or_default();
    let provider = feedback_diagnostic_string(diagnostics, "provider");
    let model = feedback_diagnostic_string(diagnostics, "model");
    let usage_context = match (provider, model) {
        (Some(provider), Some(model)) => format!(", using {provider} with {model}"),
        (Some(provider), None) => format!(", using {provider}"),
        _ => " outside an active chat".to_string(),
    };
    let mut flags = Vec::new();
    if diagnostics["hasThreadError"].as_bool().unwrap_or(false) {
        flags.push("the thread was in an error state");
    }
    if diagnostics["hasPendingApproval"].as_bool().unwrap_or(false) {
        flags.push("an approval was pending");
    }
    if diagnostics["hasPendingUserInput"].as_bool().unwrap_or(false) {
        flags.push("the agent was waiting for input");
    }
    let at_submission = if flags.is_empty() {
        "nothing pending.".to_string()
    } else {
        format!("{}.", flags.join(", "))
    };
    let message_count = diagnostics["messageCount"].as_i64().unwrap_or(0);
    let activity_count = diagnostics["activityCount"].as_i64().unwrap_or(0);
    let platform = feedback_diagnostic_string(diagnostics, "platform").unwrap_or_default();
    let viewport = feedback_diagnostic_string(diagnostics, "viewport").unwrap_or_default();
    let rows: Vec<(&str, Option<String>)> = vec![
        ("Report type", category_row.map(|(_, label, _)| (*label).to_string()).or_else(|| Some("Unspecified".to_string()))),
        ("App version", feedback_diagnostic_string(diagnostics, "appVersion")),
        ("Provider", feedback_diagnostic_string(diagnostics, "provider")),
        ("Model", feedback_diagnostic_string(diagnostics, "model")),
        ("Project kind", feedback_diagnostic_string(diagnostics, "projectKind")),
        ("Environment mode", feedback_diagnostic_string(diagnostics, "environmentMode")),
        ("Runtime mode", feedback_diagnostic_string(diagnostics, "runtimeMode")),
        ("Interaction mode", feedback_diagnostic_string(diagnostics, "interactionMode")),
        ("Session status", feedback_diagnostic_string(diagnostics, "sessionStatus")),
        ("Latest turn state", feedback_diagnostic_string(diagnostics, "latestTurnState")),
        ("Thread size", Some(format!("{message_count} messages, {activity_count} activities"))),
        ("At submission", Some(at_submission)),
        ("Platform", Some(format!("{platform}, viewport {viewport}"))),
        ("Language", feedback_diagnostic_string(diagnostics, "language")),
        ("User agent", feedback_diagnostic_string(diagnostics, "userAgent")),
        ("Submitted at", feedback_diagnostic_string(diagnostics, "submittedAt")),
    ];
    let mut lines = vec![format!("{lead} in Synara {app_version}{usage_context}."), String::new()];
    for (label, value) in rows {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            lines.push(format!("{label}: {value}"));
        }
    }
    lines.join("\n")
}

fn build_feedback_submission(s: &ShellState) -> Option<serde_json::Value> {
    let details = s.feedback_input.text.trim();
    if details.is_empty() {
        return None;
    }
    let category = s.feedback_category.clone();
    let diagnostics = build_feedback_diagnostics(s);
    let summary = format_feedback_summary(category.as_deref(), &diagnostics);
    Some(serde_json::json!({
        "category": category,
        "details": details,
        "summary": summary,
        "diagnostics": diagnostics,
    }))
}

fn submit_feedback_dialog(s: &mut ShellState) {
    if s.feedback_sending {
        return;
    }
    let Some(submission) = build_feedback_submission(s) else {
        return;
    };
    s.feedback_sending = true;
    crate::commands::send(crate::commands::ShellCommand::SubmitFeedback(submission));
}

fn sidebar_palette_rows(s: &ShellState) -> Vec<SidebarPaletteRow> {
    let raw_query = s.sidebar_palette_input.text.trim();
    let query = palette_normalize(&s.sidebar_palette_input.text);
    let mut rows = Vec::new();
    if !raw_query.is_empty() && sidebar_palette_is_browse_query(raw_query) {
        if sidebar_palette_can_browse_up(raw_query) {
            rows.push(SidebarPaletteRow {
                target: SidebarPaletteTarget::BrowseUp,
                group: "Folders",
                title: "..".into(),
                meta: String::new(),
                snippet: None,
                score: 1_000,
                recency: String::new(),
            });
        }
        for (name, full_path) in s.sidebar_palette_browse_entries.iter().take(12) {
            rows.push(SidebarPaletteRow {
                target: SidebarPaletteTarget::Folder(full_path.clone()),
                group: "Folders",
                title: name.clone(),
                meta: String::new(),
                snippet: None,
                score: 100,
                recency: String::new(),
            });
        }
        return rows;
    }
    let mut thread_candidates = Vec::new();
    for thread in s.threads.iter().filter(|thread| thread_sidebar_visible(thread)) {
        let project_name = s
            .projects
            .iter()
            .find(|project| project.id == thread.project_id)
            .map(|project| project.name.as_str())
            .unwrap_or("Unknown project");
        let mut score;
        let mut snippet = None;
        if query.is_empty() {
            score = Some(0);
        } else {
            score = palette_score_text(&thread.title, &query, 170, 145, 125);
            if score.is_none() {
                let server = s.sidebar_palette_server_matches.get(&thread.id);
                let message_text = server
                    .map(|(excerpt, _)| excerpt.as_str())
                    .unwrap_or(thread.preview.as_str());
                if let Some(message_score) = palette_score_text(message_text, &query, 165, 155, 145) {
                    score = Some(message_score);
                    snippet = palette_snippet(message_text, &query);
                } else if server.is_some() {
                    score = Some(132);
                    snippet = palette_snippet(message_text, &query);
                } else {
                    let normalized_message = palette_normalize(&thread.preview);
                    if palette_tokens_match(&query, &[normalized_message]) {
                        score = Some(132);
                        snippet = palette_snippet(&thread.preview, &query);
                    }
                }
            }
            if score.is_none() {
                score = palette_score_text(project_name, &query, 90, 80, 65);
            }
        }
        if let Some(score) = score {
            thread_candidates.push(SidebarPaletteRow {
                target: SidebarPaletteTarget::Thread(thread.id.clone()),
                group: if query.is_empty() { "Recent chats" } else { "Threads" },
                title: if thread.title.trim().is_empty() {
                    "Untitled thread".into()
                } else {
                    thread.title.clone()
                },
                meta: project_name.to_string(),
                snippet,
                score,
                recency: if thread.updated_at.is_empty() {
                    thread.created_at.clone()
                } else {
                    thread.updated_at.clone()
                },
            });
        }
    }
    thread_candidates.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.recency.cmp(&left.recency))
            .then_with(|| left.title.len().cmp(&right.title.len()))
    });
    rows.extend(
        thread_candidates
            .into_iter()
            .take(if query.is_empty() { 3 } else { 8 }),
    );

    let mut action_candidates = Vec::new();
    for (index, action) in sidebar_palette_actions().iter().enumerate() {
        if let Some(score) = sidebar_palette_action_score(action, &query) {
            action_candidates.push((index, score, action));
        }
    }
    action_candidates.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    rows.extend(
        action_candidates
            .into_iter()
            .map(|(_, score, action)| SidebarPaletteRow {
                target: SidebarPaletteTarget::Action(action.id),
                group: if query.is_empty() {
                    if action.group == "settings" { "Settings" } else { "Quick actions" }
                } else {
                    "Actions"
                },
                title: action.label.into(),
                meta: sidebar_palette_shortcut_label(s, action.shortcut_command),
                snippet: None,
                score,
                recency: String::new(),
            }),
    );

    if !query.is_empty() {
        rows.extend(
            ranked_settings_search_entries(&s.sidebar_palette_input.text)
                .into_iter()
                .filter(|entry| settings_search_entry_is_visible(s, entry))
                .map(|entry| SidebarPaletteRow {
                    target: SidebarPaletteTarget::Settings(entry),
                    group: "Settings",
                    title: entry.title.into(),
                    meta: entry.section_label.into(),
                    snippet: None,
                    score: 0,
                    recency: String::new(),
                }),
        );
    }

    if !query.is_empty() {
        let mut project_candidates = Vec::new();
        for project in &s.projects {
            let folder = std::path::Path::new(&project.root)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(project.root.as_str());
            let name_score = palette_score_text(&project.name, &query, 150, 130, 105);
            let folder_score = palette_score_text(folder, &query, 145, 120, 95);
            let root_score = if palette_normalize(&project.root).contains(&query) {
                Some(70)
            } else {
                None
            };
            let score = [name_score, folder_score, root_score]
                .into_iter()
                .flatten()
                .max();
            if let Some(score) = score {
                project_candidates.push((project, score));
            }
        }
        project_candidates.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| left.0.name.cmp(&right.0.name))
        });
        rows.extend(project_candidates.into_iter().take(6).map(|(project, score)| {
            SidebarPaletteRow {
                target: SidebarPaletteTarget::Project(project.id.clone()),
                group: "Projects",
                title: if project.name.trim().is_empty() {
                    "Untitled project".into()
                } else {
                    project.name.clone()
                },
                meta: project.root.clone(),
                snippet: None,
                score,
                recency: String::new(),
            }
        }));
    }

    if !query.is_empty() {
        rows.extend(
            palette_theme_command_modes(&query, s.dark_theme)
                .into_iter()
                .map(|mode| SidebarPaletteRow {
                    target: SidebarPaletteTarget::ThemeMode(mode),
                    group: "Configure",
                    title: palette_theme_command_title(mode),
                    meta: String::new(),
                    snippet: None,
                    score: 0,
                    recency: String::new(),
                }),
        );
    }
    rows
}

fn close_sidebar_palette(s: &mut ShellState) {
    s.sidebar_palette_open = false;
    s.sidebar_palette_input = rune::TextEdit::default();
    s.sidebar_palette_selected = 0;
    s.sidebar_palette_server_query.clear();
    s.sidebar_palette_server_matches.clear();
    s.sidebar_palette_browse_query.clear();
    s.sidebar_palette_browse_parent.clear();
    s.sidebar_palette_browse_entries.clear();
}

fn open_sidebar_palette(s: &mut ShellState) {
    s.sidebar_hidden = false;
    s.sidebar_palette_open = true;
    s.sidebar_palette_input = rune::TextEdit::default();
    s.sidebar_palette_selected = 0;
    s.sidebar_palette_server_query.clear();
    s.sidebar_palette_server_matches.clear();
    s.sidebar_palette_browse_query.clear();
    s.sidebar_palette_browse_parent.clear();
    s.sidebar_palette_browse_entries.clear();
}

fn sidebar_palette_expand_home(value: &str) -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        return value.to_string();
    }
    if value == "~" {
        return home;
    }
    if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        return std::path::Path::new(&home).join(rest).to_string_lossy().to_string();
    }
    value.to_string()
}

fn submit_sidebar_palette_browse_project(s: &mut ShellState) {
    let rows = sidebar_palette_rows(s);
    let highlighted = rows.get(s.sidebar_palette_selected.min(rows.len().saturating_sub(1)));
    let path = match highlighted.map(|row| &row.target) {
        Some(SidebarPaletteTarget::Folder(path)) => sidebar_palette_normalize_project_path(path),
        _ => sidebar_palette_expand_home(&sidebar_palette_normalize_project_path(
            &s.sidebar_palette_input.text,
        )),
    };
    if path.is_empty() || sidebar_palette_is_browse_query(&path) && !std::path::Path::new(&path).is_absolute() && !path.starts_with('~') {
        return;
    }
    if !std::path::Path::new(&path).exists() {
        let _ = std::fs::create_dir(&path);
    }
    close_sidebar_palette(s);
    crate::commands::send(crate::commands::ShellCommand::CreateProjectAtPath(path));
}

fn activate_sidebar_palette_target(s: &mut ShellState, target: SidebarPaletteTarget) {
    activate_sidebar_palette_target_inner(s, target, true);
}

fn activate_sidebar_palette_target_inner(
    s: &mut ShellState,
    target: SidebarPaletteTarget,
    persist_theme_mode: bool,
) {
    match target {
        SidebarPaletteTarget::BrowseUp => {
            if let Some(parent) = sidebar_palette_browse_parent(&s.sidebar_palette_input.text) {
                s.sidebar_palette_input = rune::TextEdit::new(&parent);
                s.sidebar_palette_selected = 0;
            }
            return;
        }
        SidebarPaletteTarget::Folder(path) => {
            let separator = palette_preferred_separator(&path);
            s.sidebar_palette_input = rune::TextEdit::new(&format!(
                "{}{separator}",
                sidebar_palette_normalize_project_path(&path)
            ));
            s.sidebar_palette_selected = 0;
            return;
        }
        _ => {}
    }
    let active_theme_command = matches!(
        &target,
        SidebarPaletteTarget::ThemeMode(mode) if s.theme_mode == *mode
    );
    if !active_theme_command {
        close_sidebar_palette(s);
    }
    match target {
        SidebarPaletteTarget::BrowseUp | SidebarPaletteTarget::Folder(_) => {}
        SidebarPaletteTarget::ThemeMode(mode) => {
            if s.theme_mode != mode {
                assign_theme_mode(s, mode);
                if persist_theme_mode {
                    save_theme_mode(&s.theme_mode);
                }
            }
        }
        SidebarPaletteTarget::Thread(thread_id) => {
            crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id));
        }
        SidebarPaletteTarget::Project(project_id) => {
            let thread_id = s
                .threads
                .iter()
                .filter(|thread| thread.project_id == project_id && thread_sidebar_visible(thread))
                .max_by(|left, right| {
                    let left_time = if left.updated_at.is_empty() {
                        &left.created_at
                    } else {
                        &left.updated_at
                    };
                    let right_time = if right.updated_at.is_empty() {
                        &right.created_at
                    } else {
                        &right.updated_at
                    };
                    left_time.cmp(right_time)
                })
                .map(|thread| thread.id.clone());
            if let Some(thread_id) = thread_id {
                crate::commands::send(crate::commands::ShellCommand::OpenThread(thread_id));
            } else {
                s.surface = "chat".into();
                s.selected_thread = None;
                s.messages.clear();
                s.transcript_visible_limit = 80;
                if !apply_sticky_model_selection(s) {
                    apply_default_or_available_model_selection(s);
                }
            }
        }
        SidebarPaletteTarget::Settings(entry) => {
            s.surface = "settings".into();
            select_settings_section(s, entry.section);
        }
        SidebarPaletteTarget::Action(action) => match action {
            "new-chat" => {
                open_new_chat_landing(s);
            }
            "new-thread" => {
                s.surface = "chat".into();
                crate::commands::send(crate::commands::ShellCommand::NewThread);
            }
            "add-project" => {
                crate::commands::send(crate::commands::ShellCommand::OpenProjectDialog);
            }
            "feedback" => {
                open_feedback_dialog(s);
            }
            "settings" => {
                s.surface = "settings".into();
                s.settings_section = "general".into();
            }
            "usage-settings" => {
                s.surface = "settings".into();
                s.settings_section = "usage".into();
            }
            "go-inbox" => {
                s.surface = "inbox".into();
                crate::commands::send(crate::commands::ShellCommand::FetchRecap);
            }
            "go-mates" => {
                s.surface = "mates".into();
            }
            "go-tasks" => {
                s.surface = "tasks".into();
                crate::commands::send(crate::commands::ShellCommand::FetchTodos);
            }
            "go-automations" => {
                s.surface = "automations".into();
                crate::commands::send(crate::commands::ShellCommand::FetchAutomations);
            }
            _ => {}
        },
    }
}

fn activate_sidebar_palette_target_tx(
    s: &mut ShellState,
    tx: &mut rune::Tx,
    target: SidebarPaletteTarget,
) {
    let settings_target = match &target {
        SidebarPaletteTarget::Settings(entry) => Some(settings_search_entry_target(entry)),
        _ => None,
    };
    let theme_scheme = match &target {
        SidebarPaletteTarget::ThemeMode(mode) if s.theme_mode != *mode => {
            Some(color_scheme_for_theme_mode(mode))
        }
        _ => None,
    };
    activate_sidebar_palette_target(s, target);
    if let Some(theme_scheme) = theme_scheme {
        tx.set_color_scheme(theme_scheme);
    }
    if let Some(settings_target) = settings_target {
        tx.scroll_key_to(settings_target, 96.0);
    }
}

fn activate_sidebar_palette_selection_tx(s: &mut ShellState, tx: &mut rune::Tx) {
    let rows = sidebar_palette_rows(s);
    if rows.is_empty() {
        return;
    }
    let index = s.sidebar_palette_selected.min(rows.len() - 1);
    let target = rows[index].target.clone();
    activate_sidebar_palette_target_tx(s, tx, target);
}

fn sidebar_palette_row_icon(
    target: &SidebarPaletteTarget,
    s: &ShellState,
    k: &Kit,
) -> El {
    match target {
        SidebarPaletteTarget::Thread(thread_id) => {
            let provider = s
                .threads
                .iter()
                .find(|thread| &thread.id == thread_id)
                .map(|thread| thread.provider.as_str())
                .unwrap_or("");
            rune::icon(provider_glyph(provider), 14.0)
                .color(k.c.text_muted)
                .into()
        }
        SidebarPaletteTarget::Project(_) | SidebarPaletteTarget::Folder(_) | SidebarPaletteTarget::BrowseUp => {
            rune::icon(&rune_theme_opencode::icons::FOLDER, 14.0)
                .color(k.c.text_muted)
                .into()
        }
        SidebarPaletteTarget::Settings(_) => rune::icon(&rune_theme_opencode::icons::SETTINGS_GEAR, 14.0)
            .color(k.c.text_muted)
            .into(),
        SidebarPaletteTarget::ThemeMode(mode) => {
            let glyph = match *mode {
                "light" => &PALETTE_SUN_ICON,
                "dark" => &PALETTE_MOON_ICON,
                _ => &PALETTE_SYSTEM_ICON,
            };
            rune::icon(glyph, 14.0).color(k.c.text_muted).into()
        }
        SidebarPaletteTarget::Action(action) => {
            let glyph = match *action {
                "settings" | "usage-settings" => &rune_theme_opencode::icons::SETTINGS_GEAR,
                "add-project" => &rune_theme_opencode::icons::FOLDER,
                "new-chat" | "new-thread" => &rune_theme_opencode::icons::PLUS,
                _ => &rune_theme_opencode::icons::CHEVRON_RIGHT,
            };
            rune::icon(glyph, 14.0).color(k.c.text_muted).into()
        }
    }
}

fn sidebar_palette_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.sidebar_palette_open {
        return el().key("sidebar-palette-none").w(0.0).h(0.0).into();
    }
    let rows = sidebar_palette_rows(s);
    let browsing = sidebar_palette_is_browse_query(s.sidebar_palette_input.text.trim());
    let browse_leaf = sidebar_palette_browse_leaf(s.sidebar_palette_input.text.trim());
    let exact_browse_entry = !browse_leaf.is_empty()
        && s
            .sidebar_palette_browse_entries
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(&browse_leaf));
    let will_create_folder = browsing
        && !browse_leaf.is_empty()
        && !exact_browse_entry
        && !palette_has_trailing_separator(s.sidebar_palette_input.text.trim());
    let selected = if rows.is_empty() {
        0
    } else {
        s.sidebar_palette_selected.min(rows.len() - 1)
    };
    let width = (win_w - 32.0).min(576.0).max(320.0);
    let mut group_count = 0usize;
    let mut previous_group = "";
    let mut content_height = 0.0f32;
    for row in &rows {
        if row.group != previous_group {
            group_count += 1;
            previous_group = row.group;
        }
        content_height += if row.snippet.is_some() { 46.0 } else { 30.0 };
    }
    content_height += group_count as f32 * 24.0 + 12.0;
    let list_height = if rows.is_empty() {
        36.0
    } else {
        content_height.clamp(0.0, 420.0)
    };

    let mut list = col().key("sidebar-palette-list")
        .w_full()
        .h(list_height)
        .scroll(rune::ScrollSpec::default())
        .px(6.0)
        .pb(8.0);
    let mut last_group = "";
    for (index, palette_row) in rows.iter().enumerate() {
        if palette_row.group != last_group {
            last_group = palette_row.group;
            list = list.child(
                row().key(format!("palette-group-{index}"))
                    .w_full()
                    .px(10.0)
                    .pt(8.0)
                    .pb(4.0)
                    .child(
                        text(palette_row.group.to_string())
                            .font(type_::UI_XS)
                            .color(k.c.text_muted),
                    ),
            );
        }
        let target = palette_row.target.clone();
        let title = palette_row.title.clone();
        let meta = palette_row.meta.clone();
        let snippet = palette_row.snippet.clone();
        let is_selected = index == selected;
        let active_theme_mode = matches!(
            &palette_row.target,
            SidebarPaletteTarget::ThemeMode(mode) if s.theme_mode == *mode
        );
        let trailing_content: El = if active_theme_mode {
            el().key(format!("palette-active-theme-{index}"))
                .size(14.0, 14.0)
                .center()
                .child(rune::icon(&rune_theme_opencode::icons::CHECK, 12.0).color(k.c.text_muted))
                .into()
        } else {
            text(meta)
                .font(type_::UI_XS)
                .color(k.c.text_faint)
                .truncate()
                .into()
        };
        let text_color = if is_selected { k.c.text_base } else { k.c.text_base };
        let row_content = col().key(format!("palette-row-content-{index}"))
            .min_w(0.0)
            .grow(1.0)
            .child(
                row().key(format!("palette-row-main-{index}"))
                    .w_full()
                    .items_center()
                    .gap(12.0)
                    .child(
                        el().key(format!("palette-title-wrap-{index}"))
                            .min_w(0.0)
                            .shrink()
                            .child(
                                text(title.clone())
                                    .font(type_::LABEL)
                                    .color(text_color)
                                    .truncate(),
                            ),
                    )
                    .child(el().key(format!("palette-main-spacer-{index}")).grow(1.0))
                    .child(trailing_content),
            )
            .child(if let Some(snippet) = snippet {
                text(snippet)
                    .font(type_::UI_XS)
                    .color(k.c.text_faint)
                    .truncate()
                    .into()
            } else {
                el().key(format!("palette-no-snippet-{index}")).h(0.0).into()
            });
        list = list.child(
            row().key(format!("palette-row-{index}"))
                .role("button")
                .label(title)
                .w_full()
                .min_h(if palette_row.snippet.is_some() { 46.0 } else { 30.0 })
                .px(10.0)
                .py(if palette_row.snippet.is_some() { 4.0 } else { 0.0 })
                .gap(12.0)
                .items_center()
                .radius(20.0)
                .fill(if is_selected {
                    if s.ui_dark_theme() {
                        crate::theme::c("#ffffff").alpha(0.10)
                    } else {
                        crate::theme::c("#000000").alpha(0.08)
                    }
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if s.ui_dark_theme() {
                    crate::theme::c("#ffffff").alpha(0.06)
                } else {
                    crate::theme::c("#000000").alpha(0.05)
                })
                .child(sidebar_palette_row_icon(&palette_row.target, s, k))
                .child(row_content)
                .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                    activate_sidebar_palette_target_tx(s, tx, target.clone());
                }),
        );
    }
    if rows.is_empty() {
        list = list.child(
            row().key("palette-no-results")
                .w_full()
                .px(10.0)
                .py(10.0)
                .child(
                    text("No results")
                        .font(type_::LABEL)
                        .color(k.c.text_muted),
                ),
        );
    }

    let input = rune::text_input(&s.sidebar_palette_input, rune::TextStyle::new(14.0, 400.0).lh(20.0))
        .key("sidebar-palette-input")
        .label("Search chats or run a command")
        .placeholder("Search chats or run a command…", k.c.text_faint)
        .grow(1.0)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .autofocus()
        .on_edit(|s: &mut ShellState| {
            s.sidebar_palette_selected = 0;
            &mut s.sidebar_palette_input
        });
    let add_button: El = if browsing {
        let has_highlighted_folder = rows
            .get(selected.min(rows.len().saturating_sub(1)))
            .map(|row| matches!(row.target, SidebarPaletteTarget::Folder(_)))
            .unwrap_or(false);
        let label = if will_create_folder { "Create & add" } else { "Add" };
        let shortcut = if has_highlighted_folder { "Ctrl+Enter" } else { "Enter" };
        el().key("sidebar-palette-add-project")
            .role("button")
            .label("Add project folder")
            .px(8.0)
            .py(3.0)
            .radius(7.0)
            .border(1.0, k.c.border_base)
            .fill(k.c.layer_02)
            .child(
                text(format!("{label}  {shortcut}"))
                    .font(type_::UI_XS)
                    .color(k.c.text_base),
            )
            .on_press(|s: &mut ShellState| submit_sidebar_palette_browse_project(s))
            .into()
    } else {
        el().key("sidebar-palette-no-add").w(0.0).h(0.0).into()
    };
    let card = motion::dialog_pop_motion(
        col().key("sidebar-palette-card")
            .w(width)
            .radius(16.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .shadow(8.0, 24.0, Color::BLACK.alpha(if s.ui_dark_theme() { 0.32 } else { 0.12 })),
    )
        .child(
            row().key("sidebar-palette-input-row")
                .w_full()
                .h(44.0)
                .px(14.0)
                .gap(8.0)
                .items_center()
                .child(input)
                .child(add_button),
        )
        .child(list);
    let x = ((win_w - width) * 0.5).max(16.0);
    let y = (win_h * 0.15).clamp(40.0, 140.0);
    el().key("sidebar-palette-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(
            el().key("sidebar-palette-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(Color::BLACK.alpha(if s.ui_dark_theme() { 0.60 } else { 0.38 }))
                .on_press(|s: &mut ShellState| close_sidebar_palette(s)),
        )
        .child(
            el().key("sidebar-palette-position")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

fn automation_dialog_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.automation_dialog_open {
        return el().key("automation-dialog-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let project_name = s.projects.iter()
        .find(|p| p.id == s.automation_project_id)
        .or_else(|| s.projects.first())
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "Project".into());
    let card = motion::dialog_pop_motion(
        col().key("automation-dialog-card")
            .w(768.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    )
        .child(
            row().key("automation-dialog-head")
                .w_full()
                .px(20.0)
                .pt(20.0)
                .items_center()
                .child(
                    rune::text_input(&s.automation_name_input, rune::TextStyle::new(18.0, 500.0))
                        .key("automation-name-input")
                        .grow(1.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("Automation title", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.automation_name_input)
                )
                .child(
                    el().key("automation-dialog-info")
                        .size(28.0, 28.0)
                        .center()
                        .child(rune::icon(&crate::central_icons::CI_CIRCLE_INFO, 16.0).color(k.c.text_muted)),
                )
                .child(
                    el().key("automation-dialog-template")
                        .role("button")
                        .label("Use template")
                        .px(10.0)
                        .py(5.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .child(text("Use template".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_template_menu_open = !s.automation_template_menu_open;
                        }),
                )
                .child(
                    el().key("automation-dialog-close")
                        .role("button")
                        .label("Close")
                        .size(28.0, 28.0)
                        .center()
                        .radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 12.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_dialog_open = false;
                        }),
                ),
        )
        .child(
            col().key("automation-dialog-body")
                .w_full()
                .px(20.0)
                .py(12.0)
                .child(
                    el().key("automation-prompt-area")
                        .w_full()
                        .h(240.0)
                        .child(
                            rune::text_input(&s.automation_prompt_input, type_::LABEL)
                                .key("automation-prompt-input")
                                .w(728.0)
                                .color(k.c.text_base)
                                .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                                .placeholder("Add prompt e.g. look for crashes in $sentry", k.c.text_muted)
                                .on_edit(|s: &mut ShellState| &mut s.automation_prompt_input)
                        ),
                ),
        )
        .child(if s.automation_schedule_kind == "cron" {
            col().key("automation-cron-row")
                .w_full()
                .px(20.0)
                .pb(8.0)
                .gap(4.0)
                .child(text("Cron expression".to_string()).font(type_::LABEL).color(k.c.text_muted))
                .child(
                    rune::text_input(&s.automation_cron_input, type_::LABEL)
                        .key("automation-cron-input")
                        .w(300.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("0 9 * * *", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.automation_cron_input)
                )
                .into()
        } else if s.automation_schedule_kind == "once" {
            col().key("automation-once-row")
                .w_full()
                .px(20.0)
                .pb(8.0)
                .gap(4.0)
                .child(text("Run at".to_string()).font(type_::LABEL).color(k.c.text_muted))
                .child(
                    rune::text_input(&s.automation_once_input, type_::LABEL)
                        .key("automation-once-input")
                        .w(300.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .placeholder("YYYY-MM-DD HH:MM", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.automation_once_input)
                )
                .into()
        } else {
            el().key("automation-cron-none").w(0.0).h(0.0).into()
        })
        .child(
            col().key("automation-dialog-runon")
                .w_full()
                .px(20.0)
                .pb(12.0)
                .gap(2.0)
                .child(
                    row().key("automation-dialog-runon-row")
                        .gap(6.0)
                        .child(text("Run on".to_string()).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted))
                        .child(text("This computer".to_string()).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_base)),
                )
                .child(text("This computer must stay awake with Synara running. Other computers can be closed.".to_string()).font(rune::TextStyle::new(12.0, 400.0)).color(k.c.text_muted)),
        )
        .child(
            row().key("automation-dialog-footer")
                .w_full()
                .px(16.0)
                .pb(16.0)
                .pt(4.0)
                .items_center()
                .gaps(6.0, 6.0)
                .flex_wrap()
                .child(
                    row().key("automation-chip-worktree")
                        .role("button")
                        .label("Worktree mode")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_WORKTREE, 12.0).color(k.c.text_muted))
                        .child(text(s.automation_worktree_mode.clone()).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_worktree_menu_open = !s.automation_worktree_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        }),
                )
                .child(
                    row().key("automation-chip-project")
                        .role("button")
                        .label("Project")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 12.0).color(k.c.text_muted))
                        .child(text(project_name).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_project_menu_open = !s.automation_project_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        }),
                )
                .child({
                    let kind_label = match s.automation_schedule_kind.as_str() {
                        "manual" => "Manual",
                        "once" => "Once",
                        "hourly" => "Hourly",
                        "daily" => "Daily",
                        "weekdays" => "Weekdays",
                        "weekly" => "Weekly",
                        "custom" => "Custom",
                        "cron" => "Cron",
                        _ => "Hourly",
                    };
                    row().key("automation-chip-schedule")
                        .role("button")
                        .label("Schedule")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&crate::central_icons::CI_CLOCK, 12.0).color(k.c.text_muted))
                        .child(text(kind_label.to_string()).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_schedule_menu_open = !s.automation_schedule_menu_open;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child(if s.automation_schedule_kind == "weekly" {
                    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
                    let day_label = days[(s.automation_day_of_week.clamp(0, 6)) as usize];
                    row().key("automation-chip-day")
                        .role("button")
                        .label("Day of week")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(text(day_label.to_string()).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_day_menu_open = !s.automation_day_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_model_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                            s.automation_interval_menu_open = false;
                        })
                        .into()
                } else {
                    el().key("automation-chip-day-none").w(0.0).h(0.0).into()
                })
                .child(if s.automation_schedule_kind == "custom" {
                    let interval_label = if s.automation_interval % 3600 == 0 {
                        format!("Every {}h", s.automation_interval / 3600)
                    } else if s.automation_interval % 60 == 0 {
                        format!("Every {}m", s.automation_interval / 60)
                    } else {
                        format!("Every {}s", s.automation_interval)
                    };
                    row().key("automation-chip-interval")
                        .role("button")
                        .label("Interval")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(text(interval_label).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_interval_menu_open = !s.automation_interval_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_model_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                            s.automation_day_menu_open = false;
                        })
                        .into()
                } else {
                    el().key("automation-chip-interval-none").w(0.0).h(0.0).into()
                })
                .child({
                    let model_label = s.automation_model.rsplit('/').next().unwrap_or(&s.automation_model).to_string();
                    row().key("automation-chip-model")
                        .role("button")
                        .label("Model")
                        .px(8.0).py(4.0).gap(4.0).items_center().radius(6.0)
                        .child(rune::icon(&crate::rail_icons::ADAPTIVE_DOTS, 12.0).color(k.c.text_muted))
                        .child(text(model_label).font(type_::LABEL).color(k.c.text_base))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 9.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_model_menu_open = !s.automation_model_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child({
                    let mode_label = match s.automation_mode.as_str() {
                        "heartbeat" => "Heartbeat",
                        "dedicated" => "Dedicated",
                        _ => "Standalone",
                    };
                    row().key("automation-chip-mode")
                        .role("button")
                        .label(mode_label)
                        .size(28.0, 28.0).center().radius(6.0)
                        .child(rune::icon(&rune_theme_opencode::icons::CUBE, 14.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_mode_menu_open = !s.automation_mode_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_runtime_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child({
                    let rt_label = if s.automation_runtime == "full-access" { "Full access" } else { "Approval required" };
                    row().key("automation-chip-runtime")
                        .role("button")
                        .label(rt_label)
                        .size(28.0, 28.0).center().radius(6.0)
                        .child(rune::icon(if s.automation_runtime == "full-access" { &crate::central_icons::CI_SHIELD } else { &crate::central_icons::CI_BRAIN }, 14.0).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.automation_runtime_menu_open = !s.automation_runtime_menu_open;
                            s.automation_schedule_menu_open = false;
                            s.automation_worktree_menu_open = false;
                            s.automation_project_menu_open = false;
                            s.automation_mode_menu_open = false;
                            s.automation_iterations_menu_open = false;
                        })
                })
                .child(el().key("automation-dialog-footer-spacer").grow(1.0))
                .child(
                    el().key("automation-dialog-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("Cancel".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_dialog_open = false;
                        }),
                )
                .child(
                    el().key("automation-dialog-create")
                        .role("button")
                        .label("Create")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(crate::theme::c(if dark { "#f5f5f5" } else { "#0e0e0e" }))
                        .child(text("Create".to_string()).font(type_::LABEL).color(crate::theme::c(if dark { "#0e0e0e" } else { "#f5f5f5" })))
                        .on_press(|s: &mut ShellState| {
                            let name = s.automation_name_input.text.clone();
                            let prompt = s.automation_prompt_input.text.clone();
                            let project = if s.automation_project_id.is_empty() {
                                s.projects.first().map(|p| p.id.clone()).unwrap_or_default()
                            } else {
                                s.automation_project_id.clone()
                            };
                            if !name.trim().is_empty() && !project.is_empty() {
                                crate::commands::send(crate::commands::ShellCommand::CreateAutomation(project, name, prompt, s.automation_schedule_kind.clone(), s.automation_worktree_mode.clone(), s.automation_mode.clone(), s.automation_runtime.clone(), s.automation_iterations.clone(), s.automation_model.clone(), s.automation_day_of_week, s.automation_interval, s.automation_cron_input.text.clone(), s.automation_once_input.text.clone()));
                            }
                        }),
                ),
        );
    // upstream modal: dim backdrop + centered card. the 1200x800 offsets are the
    // reference layout; extra window space is split equally on both sides.
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    let mut root = el().key("automation-dialog-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("automation-dialog-pos")
                .pin(Some(216.0 + x_shift), Some(110.0 + y_shift), None, None)
                .child(card),
        );
    if s.automation_schedule_menu_open {
        let kinds: [(&str, &str); 8] = [
            ("manual", "Manual"),
            ("once", "Once"),
            ("hourly", "Hourly"),
            ("daily", "Daily"),
            ("weekdays", "Weekdays"),
            ("weekly", "Weekly"),
            ("custom", "Custom"),
            ("cron", "Cron"),
        ];
        let mut menu = col().key("automation-schedule-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in kinds {
            let selected = s.automation_schedule_kind == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-schedule-{value}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-schedule-label-{value}")).grow(1.0).child(
                            text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-schedule-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_schedule_kind = v.clone();
                        s.automation_schedule_menu_open = false;
                    }),
            );
        }
        // the schedule chip sits in the dialog footer; card is pinned at (216,110) and
        // the footer row lands near y 690, so the menu opens just above it.
        root = root.child(
            el().key("automation-schedule-menu-pos")
                .pin(Some(420.0 + x_shift), Some(266.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_worktree_menu_open {
        let mut menu = col().key("automation-worktree-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for value in ["auto", "worktree", "local"] {
            let selected = s.automation_worktree_mode == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-worktree-{value}"))
                    .role("button")
                    .label(value)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-worktree-label-{value}")).grow(1.0).child(
                            text(value.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-worktree-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_worktree_mode = v.clone();
                        s.automation_worktree_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-worktree-menu-pos")
                .pin(Some(232.0 + x_shift), Some(392.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_project_menu_open {
        let mut menu = col().key("automation-project-menu")
            .w(220.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for proj in &s.projects {
            let selected = s.automation_project_id == proj.id
                || (s.automation_project_id.is_empty() && s.projects.first().map(|p| p.id.clone()) == Some(proj.id.clone()));
            let pid = proj.id.clone();
            let pname = proj.name.clone();
            menu = menu.child(
                row().key(format!("automation-project-{}", proj.id))
                    .role("button")
                    .label(&proj.name)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-project-label-{}", proj.id)).grow(1.0).child(
                            text(pname).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-project-no-{}", proj.id)).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_project_id = pid.clone();
                        s.automation_project_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-project-menu-pos")
                .pin(Some(310.0 + x_shift), Some(392.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_mode_menu_open {
        let mut menu = col().key("automation-mode-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in [("standalone", "Standalone"), ("dedicated", "Dedicated"), ("heartbeat", "Heartbeat")] {
            let selected = s.automation_mode == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-mode-{value}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-mode-label-{value}")).grow(1.0).child(
                            text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-mode-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_mode = v.clone();
                        s.automation_mode_menu_open = false;
                    }),
            );
        }
        menu = menu
            .child(el().key("automation-mode-menu-sep").w_full().h(1.0).my(3.0).fill(k.c.border_base))
            .child(
                text("Max iterations".to_string())
                    .font(type_::MONO_CAPTION)
                    .color(k.c.text_faint)
                    .px(10.0)
                    .py(3.0),
            );
        for (value, label) in [("", "Unlimited"), ("10", "10 runs"), ("25", "25 runs"), ("50", "50 runs"), ("100", "100 runs"), ("250", "250 runs")] {
            let selected = s.automation_iterations == value;
            let v = value.to_string();
            let key = if value.is_empty() { "unlimited".to_string() } else { value.to_string() };
            menu = menu.child(
                row().key(format!("automation-iterations-{key}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-iterations-label-{key}")).grow(1.0).child(
                            text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-iterations-no-{key}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_iterations = v.clone();
                        s.automation_mode_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-mode-menu-pos")
                .pin(Some(520.0 + x_shift), Some(392.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_runtime_menu_open {
        let mut menu = col().key("automation-runtime-menu")
            .w(180.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in [("approval-required", "Approval required"), ("full-access", "Full access")] {
            let selected = s.automation_runtime == value;
            let v = value.to_string();
            menu = menu.child(
                row().key(format!("automation-runtime-{value}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-runtime-label-{value}")).grow(1.0).child(
                            text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-runtime-no-{value}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_runtime = v.clone();
                        s.automation_runtime_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-runtime-menu-pos")
                .pin(Some(610.0 + x_shift), Some(418.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_day_menu_open {
        let days = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
        let mut menu = col().key("automation-day-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (i, day) in days.iter().enumerate() {
            let selected = s.automation_day_of_week == i as i32;
            let idx = i as i32;
            menu = menu.child(
                row().key(format!("automation-day-{i}"))
                    .role("button")
                    .label(day.to_string())
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-day-label-{i}")).grow(1.0).child(
                            text(day.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-day-no-{i}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_day_of_week = idx;
                        s.automation_day_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-day-menu-pos")
                .pin(Some(500.0 + x_shift), Some(290.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_interval_menu_open {
        let presets: [(i64, &str); 6] = [
            (300, "Every 5m"),
            (900, "Every 15m"),
            (1800, "Every 30m"),
            (3600, "Every 1h"),
            (7200, "Every 2h"),
            (21600, "Every 6h"),
        ];
        let mut menu = col().key("automation-interval-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (seconds, label) in presets {
            let selected = s.automation_interval == seconds;
            menu = menu.child(
                row().key(format!("automation-interval-{seconds}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-interval-label-{seconds}")).grow(1.0).child(
                            text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-interval-no-{seconds}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_interval = seconds;
                        s.automation_interval_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-interval-menu-pos")
                .pin(Some(520.0 + x_shift), Some(300.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_template_menu_open {
        // verbatim upstream AUTOMATION_TEMPLATES (en locale).
        let templates: [(&str, &str, &str); 3] = [
            ("triage", "Triage new crashes", "Triage crashes"),
            ("deps", "Update dependencies", "Update dependencies"),
            ("standup", "Daily standup summary", "Daily summary"),
        ];
        let prompts: [(&str, &str); 3] = [
            ("triage", "Look for new crashes in $sentry and open a fix PR for the most impactful one."),
            ("deps", "Check for outdated dependencies, bump the safe minor and patch versions, then run the tests."),
            ("standup", "Summarize what changed on the main branch in the last 24 hours as a short standup update."),
        ];
        let mut menu = col().key("automation-template-menu")
            .w(240.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (key, label, name) in templates {
            let prompt = prompts.iter().find(|(k2, _)| *k2 == key).map(|(_, p)| p.to_string()).unwrap_or_default();
            let name_owned = name.to_string();
            menu = menu.child(
                row().key(format!("automation-template-{key}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .child(text(label.to_string()).font(type_::LABEL).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| {
                        s.automation_name_input = rune::TextEdit::new(&name_owned);
                        s.automation_prompt_input = rune::TextEdit::new(&prompt);
                        s.automation_template_menu_open = false;
                    }),
            );
        }
        // the Use template button sits in the dialog header at the right; menu opens below it.
        root = root.child(
            el().key("automation-template-menu-pos")
                .pin(Some(730.0 + x_shift), Some(190.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_model_menu_open {
        let mut menu = col().key("automation-model-menu")
            .w(240.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for m in s
            .models
            .iter()
            .filter(|model| provider_enabled(s, &model.provider))
            .take(12)
        {
            let selected = s.automation_model == m.slug;
            let slug = m.slug.clone();
            let label = if m.name.is_empty() { m.slug.clone() } else { m.name.clone() };
            menu = menu.child(
                row().key(format!("automation-model-{}", m.slug.replace('/', "-")))
                    .role("button")
                    .label(&label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-model-label-{}", m.slug.replace('/', "-"))).grow(1.0).child(
                            text(label.clone()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-model-no-{}", m.slug.replace('/', "-"))).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_model = slug.clone();
                        s.automation_model_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-model-menu-pos")
                .pin(Some(460.0 + x_shift), Some(170.0 + y_shift), None, None)
                .child(menu),
        );
    }
    if s.automation_iterations_menu_open {
        let mut menu = col().key("automation-iterations-menu")
            .w(160.0)
            .py(4.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base);
        for (value, label) in [("", "Unlimited"), ("10", "10 runs"), ("25", "25 runs"), ("50", "50 runs"), ("100", "100 runs"), ("250", "250 runs")] {
            let selected = s.automation_iterations == value;
            let v = value.to_string();
            let key = if value.is_empty() { "unlimited".to_string() } else { value.to_string() };
            menu = menu.child(
                row().key(format!("automation-iterations-{key}"))
                    .role("button")
                    .label(label)
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .items_center()
                    .child(
                        el().key(format!("automation-iterations-label-{key}")).grow(1.0).child(
                            text(label.to_string()).font(type_::LABEL).color(k.c.text_base),
                        ),
                    )
                    .child(if selected {
                        text("✓".to_string()).font(type_::LABEL).color(k.c.text_accent).into()
                    } else {
                        el().key(format!("automation-iterations-no-{key}")).w(8.0).into()
                    })
                    .on_press(move |s: &mut ShellState| {
                        s.automation_iterations = v.clone();
                        s.automation_iterations_menu_open = false;
                    }),
            );
        }
        root = root.child(
            el().key("automation-iterations-menu-pos")
                .pin(Some(760.0 + x_shift), Some(314.0 + y_shift), None, None)
                .child(menu),
        );
    }
    root.into()
}

#[cfg(test)]
mod shortcut_recorder_keycap_tests {
    use super::split_shortcut_label_for_keycaps;

    #[test]
    fn windows_keycap_split_handles_modifier_preview_and_plus_key() {
        if cfg!(target_os = "macos") {
            return;
        }
        assert_eq!(split_shortcut_label_for_keycaps("Ctrl+"), vec!["Ctrl"]);
        assert_eq!(split_shortcut_label_for_keycaps("Ctrl+Shift+K"), vec!["Ctrl", "Shift", "K"]);
        assert_eq!(split_shortcut_label_for_keycaps("Ctrl++"), vec!["Ctrl", "+"]);
        assert_eq!(split_shortcut_label_for_keycaps("+"), vec!["+"]);
    }

    #[test]
    fn recorder_prepopulates_binding_and_external_removal_is_stale_until_frozen() {
        let mut s = crate::state::ShellState::default();
        let rule = serde_json::json!({
            "command":"sidebar.toggle",
            "shortcut":{"key":"y","modKey":true,"metaKey":false,"ctrlKey":false,"altKey":true,"shiftKey":false},
        });
        s.keybindings = vec![rule.clone()];
        super::open_shortcut_recorder(
            &mut s,
            "sidebar.toggle",
            "Toggle sidebar",
            "Collapse or reveal the sidebar shell.",
            Some(rule.clone()),
        );
        let recorder = s.shortcut_recorder.clone().expect("recorder opens");
        assert_eq!(recorder.recorded, rule.get("shortcut").cloned());
        assert!(!super::shortcut_recorder_stale(&s, &recorder));

        s.keybindings.clear();
        assert!(super::shortcut_recorder_stale(&s, &recorder));
        let mut frozen = recorder;
        frozen.frozen_keybindings = Some(Vec::new());
        assert!(!super::shortcut_recorder_stale(&s, &frozen));
    }
}

fn shortcut_catalog_rows() -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    vec![
        ("sidebar.toggle", "Toggle sidebar", "Collapse or reveal the sidebar shell.", platform_shortcut_label("\u{2318}B", "Ctrl+B")),
        ("sidebar.addProject", "Add project", "Open the Create project dialog to import a local folder.", platform_shortcut_label("\u{21e7}\u{2318}O", "Ctrl+Shift+O")),
        ("sidebar.search", "Search projects and threads", "Open the sidebar search palette from anywhere in the app.", platform_shortcut_label("\u{2318}K", "Ctrl+K")),
        ("sidebar.activity", "Toggle Activity", "Show or hide running tasks, completed work, and items that need attention.", platform_shortcut_label("\u{2325}\u{2318}U", "Ctrl+Alt+U")),
        ("sidebar.importThread", "Import thread", "Bring an existing conversation into the current workspace.", platform_shortcut_label("\u{2318}I", "Ctrl+I")),
        ("space.previous", "Previous space", "Switch to the previous project space and restore its last working context.", platform_shortcut_label("\u{2325}\u{2318}Left", "Ctrl+Alt+Left")),
        ("space.next", "Next space", "Switch to the next project space and restore its last working context.", platform_shortcut_label("\u{2325}\u{2318}Right", "Ctrl+Alt+Right")),
        ("terminal.toggle", "Toggle terminal", "Show or hide the terminal for the current thread.", platform_shortcut_label("\u{2318}J", "Ctrl+J")),
        ("terminal.workspace.newFullWidth", "New full-width terminal", "Open a terminal workspace using the full chat width.", platform_shortcut_label("\u{21e7}\u{2318}J", "Ctrl+Shift+J")),
        ("terminal.close", "Close terminal", "Close the active terminal session.", platform_shortcut_label("\u{2318}W", "Ctrl+W")),
        ("browser.toggle", "Toggle browser", "Show or hide the embedded browser dock.", platform_shortcut_label("\u{21e7}\u{2318}B", "Ctrl+Shift+B")),
        ("sidechat.toggle", "Toggle side chat", "Show or hide the side chat dock.", platform_shortcut_label("\u{2325}\u{2318}S", "Ctrl+Alt+S")),
        ("chat.new", "New thread", "Start a fresh thread in the current project, or the most recent one.", platform_shortcut_label("\u{2318}N", "Ctrl+N")),
        ("chat.newLatestProject", "New thread in latest project", "Jump back into the most recently used project with a new thread.", platform_shortcut_label("\u{21e7}\u{2318}N", "Ctrl+Shift+N")),
        ("chat.newChat", "New chat", "Open the empty chat landing view.", platform_shortcut_label("\u{2325}\u{2318}N", "Ctrl+Alt+N")),
        ("chat.newTerminal", "New terminal thread", "Create a thread that opens directly into terminal mode.", platform_shortcut_label("\u{21e7}\u{2318}T", "Ctrl+Shift+T")),
        ("chat.newClaude", "New Claude thread", "Start a fresh thread with Claude selected.", platform_shortcut_label("\u{2325}\u{2318}C", "Ctrl+Alt+C")),
        ("chat.newCodex", "New Codex thread", "Start a fresh thread with Codex selected.", platform_shortcut_label("\u{2325}\u{2318}X", "Ctrl+Alt+X")),
        ("threadTab.close", "Close tab", "Close the current thread tab.", platform_shortcut_label("\u{2318}W", "Ctrl+W")),
        ("modelPicker.toggle", "Model picker", "Open the composer provider and model picker.", platform_shortcut_label("\u{21e7}\u{2318}M", "Ctrl+Shift+M")),
        ("model.next", "Next model", "Cycle to the next model for the active provider.", platform_shortcut_label("\u{2325}]", "Alt+]")),
        ("model.previous", "Previous model", "Cycle to the previous model for the active provider.", platform_shortcut_label("\u{2325}[", "Alt+[")),
        ("composer.focus.toggle", "Focus composer", "Move keyboard focus to the composer.", platform_shortcut_label("\u{2318}L", "Ctrl+L")),
        ("chat.find", "Find in chat", "Search within the current conversation.", platform_shortcut_label("\u{2318}F", "Ctrl+F")),
        ("settings.usage", "Usage settings", "Open Usage in Settings.", platform_shortcut_label("\u{21e7}\u{2318}U", "Ctrl+Shift+U")),
        ("thread.copyId", "Copy thread ID", "Copy the current thread's identifier.", platform_shortcut_label("\u{21e7}\u{2318}C", "Ctrl+Shift+C")),
        ("thread.archive", "Archive thread", "Archive the current thread.", platform_shortcut_label("\u{2325}\u{21e7}\u{2318}A", "Ctrl+Alt+Shift+A")),
        ("chat.visible.next", "Next visible chat", "Move to the next visible chat.", platform_shortcut_label("\u{21e7}\u{2318}]", "Ctrl+Shift+]")),
        ("chat.visible.previous", "Previous visible chat", "Move to the previous visible chat.", platform_shortcut_label("\u{21e7}\u{2318}[", "Ctrl+Shift+[")),
        ("chat.attention.next", "Next chat needing attention", "Open the next chat that needs input or review.", platform_shortcut_label("\u{2325}\u{2318}A", "Ctrl+Alt+A")),
        ("space.jump.1", "Jump to Void", "Switch straight to the Void tab of the space switcher.", ""),
        ("space.jump.2", "Jump to space 2", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.3", "Jump to space 3", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.4", "Jump to space 4", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.5", "Jump to space 5", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.6", "Jump to space 6", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.7", "Jump to space 7", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.8", "Jump to space 8", "Switch straight to this tab of the space switcher.", ""),
        ("space.jump.9", "Jump to space 9", "Switch straight to this tab of the space switcher.", ""),
        ("chat.newCursor", "New Cursor thread", "Start a fresh thread with Cursor selected.", ""),
        ("chat.split", "Split chat", "Open the current conversation in a second pane.", ""),
        ("view.recent.previous", "Previous recent view", "Cycle backward through recently opened primary views.", ""),
        ("view.recent.next", "Next recent view", "Cycle forward through recently opened primary views.", ""),
        ("model.effort.next", "Next model effort", "Cycle the model's available effort levels and briefly show the selected level.", ""),
        ("traitsPicker.toggle", "Reasoning picker", "Open the composer reasoning and trait controls.", ""),
        ("search.files", "Search files", "Open the workspace file-name search palette.", ""),
        ("search.content", "Search snippets", "Open the workspace content search palette across file snippets.", ""),
        ("terminal.new", "Focus terminal", "Open or focus the terminal panel for this thread.", ""),
        ("terminal.workspace.terminal", "Terminal tab", "Switch the terminal workspace to the terminal tab.", ""),
        ("terminal.workspace.chat", "Chat tab", "Switch the terminal workspace to the chat tab.", ""),
        ("terminal.workspace.closeActive", "Close active terminal", "Close the active terminal workspace tab.", ""),
        ("diff.toggle", "Toggle diff", "Open or close the working tree diff panel.", ""),
        ("diff.change.next", "Next change", "Jump the diff viewport to the next changed file.", ""),
        ("diff.change.previous", "Previous change", "Jump the diff viewport to the previous changed file.", ""),
        ("device.toggle", "Toggle iOS Simulator", "Reveal the iOS Simulator panel for the active thread. macOS servers only.", ""),
        ("thread.snooze", "Snooze thread", "Open the snooze date and time picker for the active chat.", ""),
        ("thread.markUnread", "Mark thread unread", "Mark the active chat unread and restore its dismissed notification.", ""),
        ("threadTab.previous", "Previous tab", "Switch to the open thread tab on the left of the active one.", ""),
        ("threadTab.next", "Next tab", "Switch to the open thread tab on the right of the active one.", ""),
        ("threadTab.jump.1", "Jump to tab 1", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.2", "Jump to tab 2", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.3", "Jump to tab 3", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.4", "Jump to tab 4", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.5", "Jump to tab 5", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.6", "Jump to tab 6", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.7", "Jump to tab 7", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.8", "Jump to tab 8", "Switch straight to an open thread tab, counted from the left.", ""),
        ("threadTab.jump.9", "Jump to tab 9", "Switch straight to an open thread tab, counted from the left.", ""),
        ("thread.jump.1", "Jump to visible thread 1", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.2", "Jump to visible thread 2", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.3", "Jump to visible thread 3", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.4", "Jump to visible thread 4", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.5", "Jump to visible thread 5", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.6", "Jump to visible thread 6", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.7", "Jump to visible thread 7", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.8", "Jump to visible thread 8", "Focus a visible thread directly from the sidebar number row.", ""),
        ("thread.jump.9", "Jump to visible thread 9", "Focus a visible thread directly from the sidebar number row.", ""),
        ("editor.openFavorite", "Open in favorite editor", "Send the current thread or workspace target to your preferred editor.", ""),
        ("git.commitAndPush", "Commit and push", "Commit pending changes and push the active thread's repo.", ""),
        ("editor.file.save", "Save file", "Save the file open in the editor.", platform_shortcut_label("\u{2318}S", "Ctrl+S")),
    ]
}

fn shortcut_command_label(command: &str) -> String {
    for (prefix, noun) in [
        ("threadTab.jump.", "tab"),
        ("thread.jump.", "visible thread"),
        ("space.jump.", "space"),
    ] {
        if let Some(number) = command.strip_prefix(prefix) {
            if number.len() == 1 && number.bytes().all(|byte| (b'1'..=b'9').contains(&byte)) {
                if prefix == "space.jump." && number == "1" {
                    return "Jump to Void".into();
                }
                return format!("Jump to {noun} {number}");
            }
        }
    }
    shortcut_catalog_rows()
        .into_iter()
        .find(|(candidate, _, _, _)| *candidate == command)
        .map(|(_, label, _, _)| label.to_string())
        .unwrap_or_else(|| command.to_string())
}

fn join_recorder_phrases(phrases: &[String]) -> String {
    match phrases.len() {
        0 => String::new(),
        1 => phrases[0].clone(),
        2 => phrases.join(" and "),
        count => format!("{}, {} and {} more", phrases[0], phrases[1], count - 2),
    }
}

fn join_recorder_labels(labels: &[String]) -> String {
    let quoted = labels
        .iter()
        .map(|label| format!("“{label}”"))
        .collect::<Vec<_>>();
    join_recorder_phrases(&quoted)
}

/// Splits a display chord into one label per physical keycap. Windows labels
/// use '+' as a separator, with a trailing '+' meaning the key itself; macOS
/// labels are modifier glyphs followed by the final key.
fn split_shortcut_label_for_keycaps(label: &str) -> Vec<String> {
    if cfg!(target_os = "macos") {
        let chars = label.chars().collect::<Vec<_>>();
        let mut parts = Vec::new();
        let mut index = 0;
        while index < chars.len()
            && matches!(chars[index], '\u{2303}' | '\u{2325}' | '\u{21e7}' | '\u{2318}')
        {
            parts.push(chars[index].to_string());
            index += 1;
        }
        let key = chars[index..].iter().collect::<String>();
        if !key.is_empty() {
            parts.push(key);
        }
        return parts;
    }

    // A modifier-only preview ends in the separator because there is no key
    // yet. Strip that dangling separator, while preserving "Ctrl++" (the plus
    // key) and a lone plus key.
    let label = if label.len() > 1 && label.ends_with('+') && !label.ends_with("++") {
        &label[..label.len() - 1]
    } else {
        label
    };
    let mut parts = Vec::new();
    let mut start = 0;
    for (index, character) in label.char_indices() {
        if character == '+' && index + 1 < label.len() {
            if index > start {
                parts.push(label[start..index].to_string());
            }
            start = index + 1;
        }
    }
    if start < label.len() {
        parts.push(label[start..].to_string());
    }
    parts
}

fn recorder_mods_have_any(mods: rune::Mods) -> bool {
    mods.shift || mods.alt || mods.ctrl || mods.logo
}

fn shortcut_from_recorder_mods(mods: rune::Mods) -> serde_json::Value {
    let is_mac = cfg!(target_os = "macos");
    serde_json::json!({
        "key": "",
        "modKey": if is_mac { mods.logo } else { mods.ctrl },
        "metaKey": if is_mac { false } else { mods.logo },
        "ctrlKey": if is_mac { mods.ctrl } else { false },
        "altKey": mods.alt,
        "shiftKey": mods.shift,
    })
}

fn recorder_shortcut_label(
    recorder: &crate::state::ShortcutRecorderState,
    shortcut: &serde_json::Value,
) -> String {
    if recorder.numbered {
        let mut display = shortcut.clone();
        if let Some(object) = display.as_object_mut() {
            object.insert("key".into(), serde_json::json!("1"));
        }
        format!("{}–9", crate::keybindings::format_shortcut_label(&display))
    } else {
        crate::keybindings::format_shortcut_label(shortcut)
    }
}

fn shortcut_recorder_keycap(
    key: String,
    label: String,
    pressed: bool,
    pending: bool,
    k: &Kit,
    dark: bool,
) -> El {
    let characters = label.chars().count();
    let width = if characters > 1 {
        (28.0 + characters as f32 * 7.2).max(48.0)
    } else {
        48.0
    };
    let skirt = if dark {
        crate::theme::c("#00000099")
    } else {
        crate::theme::c("#20212424")
    };
    let cap_top = if dark { k.c.layer_02 } else { k.c.layer_01 };
    let cap_bottom = if dark { k.c.layer_01 } else { k.c.layer_02 };
    el().key(key)
        .w(width)
        .h(51.0)
        .radius(9.0)
        .fill(skirt)
        .opacity(if pending { 0.45 } else { 1.0 })
        .child(
            el().key(format!("{}-cap", label.replace(' ', "-")))
                .w(width)
                .h(48.0)
                .center()
                .radius(9.0)
                .border(1.0, k.c.border_base)
                .linear_gradient(
                    90.0f32.to_radians(),
                    [(0.0, cap_top), (1.0, cap_bottom)],
                )
                .offset(0.0, if pressed { 3.0 } else { 0.0 })
                .child(
                    text(label)
                        .font(rune::TextStyle::new(14.0, 500.0))
                        .color(k.c.text_base),
                ),
        )
}

fn shortcut_recorder_status_row(
    body: String,
    tone: &str,
    k: &Kit,
    dark: bool,
) -> El {
    let (color, icon) = match tone {
        "problem" => (crate::theme::c("#e5484d"), Some(&rune_theme_opencode::icons::WARNING)),
        "warning" => (
            crate::theme::c(if dark { "#f4c06a" } else { "#8a5a19" }),
            Some(&rune_theme_opencode::icons::WARNING),
        ),
        "success" => (
            crate::theme::c("#22c55e"),
            Some(&rune_theme_opencode::icons::CIRCLE_CHECK),
        ),
        _ => (k.c.text_muted, None),
    };
    let has_icon = icon.is_some();
    let mut status = row().key("shortcut-recorder-status")
        .w_full()
        .min_h(36.0)
        .items_start()
        .gap(6.0);
    if let Some(icon) = icon {
        status = status.child(
            el().key("shortcut-recorder-status-icon")
                .w(14.0)
                .h(18.0)
                .center()
                .child(rune::icon(icon, 14.0).color(color)),
        );
    }
    let body_color = if tone == "success" { k.c.text_base } else { color };
    status
        .child(
            text(body)
                .w(if has_icon { 316.0 } else { 330.0 })
                .wrap()
                .font(type_::UI_SM)
                .color(body_color),
        )
        .into()
}

fn shortcut_recorder_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let Some(recorder) = s.shortcut_recorder.clone() else {
        return el().key("shortcut-recorder-none").w(0.0).h(0.0).into();
    };
    let dark = s.ui_dark_theme();
    let stale = shortcut_recorder_stale(s, &recorder);
    let assessment = shortcut_assessment(s, &recorder);
    let has_recorded = recorder.recorded.is_some();
    let valid = has_recorded && assessment.ready() && !recorder.unsupported_key && !stale;
    let conflicts = if valid { assessment.conflicts.clone() } else { Vec::new() };
    let problem = if stale {
        Some("This shortcut changed while the dialog was open. Close it and try again.".to_string())
    } else if recorder.unsupported_key {
        Some("That key can't be used in a shortcut. Try another.".to_string())
    } else if !recorder.error.is_empty() {
        Some(recorder.error.clone())
    } else {
        assessment.problem.clone()
    };

    let title = recorder.label.clone();
    let instructions = if recorder.replacing_rule.is_some() {
        "Press the new keys to change its shortcut."
    } else {
        "Choose the keys that run it."
    };
    let customized = s.keybindings_loaded && shortcut_commands_customized(s, &recorder.commands);
    let can_reset = customized && !stale;
    let reset_takeovers = if can_reset {
        shortcut_reset_takeovers_for_commands(s, &recorder.commands)
    } else {
        Vec::new()
    };
    let confirm_reset = recorder.reset_confirm && !reset_takeovers.is_empty();
    let reset_warning = if confirm_reset && problem.is_none() {
        let parts = reset_takeovers
            .iter()
            .map(|rule| {
                let shortcut = rule
                    .get("shortcut")
                    .map(crate::keybindings::format_shortcut_label)
                    .unwrap_or_else(|| "shortcut".into());
                let label = rule
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .map(shortcut_command_label)
                    .unwrap_or_else(|| "another command".into());
                format!("{shortcut} from “{label}”")
            })
            .collect::<Vec<_>>();
        format!("Resetting takes back {}.", join_recorder_phrases(&parts))
    } else {
        String::new()
    };

    let shortcut_status_label = recorder
        .recorded
        .as_ref()
        .map(|shortcut| recorder_shortcut_label(&recorder, shortcut))
        .unwrap_or_default();
    let mut conflict_labels = Vec::<String>::new();
    for rule in &conflicts {
        if let Some(command) = rule.get("command").and_then(serde_json::Value::as_str) {
            let label = shortcut_command_label(command);
            if !conflict_labels.contains(&label) {
                conflict_labels.push(label);
            }
        }
    }
    let caution = if valid {
        recorder
            .recorded
            .as_ref()
            .zip(recorder.typed_character.as_ref())
            .map(|(shortcut, character)| {
                format!(
                    "On your keyboard, {} types “{}”. Saving it stops those keys from typing it.",
                    recorder_shortcut_label(&recorder, shortcut),
                    character
                )
            })
    } else {
        None
    };

    let (status_body, status_tone) = if let Some(problem) = problem.as_ref() {
        (problem.clone(), "problem")
    } else if !reset_warning.is_empty() {
        (reset_warning.clone(), "warning")
    } else if valid {
        let conflict_text = if conflict_labels.is_empty() {
            String::new()
        } else {
            format!(
                "{shortcut_status_label} already runs {}. Saving moves it here.",
                join_recorder_labels(&conflict_labels)
            )
        };
        if !conflict_text.is_empty() || caution.is_some() {
            let body = match (conflict_text.is_empty(), caution) {
                (false, Some(caution)) => format!("{conflict_text} {caution}"),
                (false, None) => conflict_text,
                (true, Some(caution)) => caution,
                (true, None) => String::new(),
            };
            (body, "warning")
        } else {
            (format!("{shortcut_status_label} is available"), "success")
        }
    } else if recorder.numbered {
        ("Hold the modifiers, then press any number key.".to_string(), "muted")
    } else if cfg!(target_os = "macos") {
        ("Use ⌘, ⌥ or ⌃ with any key, or an F-key on its own.".to_string(), "muted")
    } else {
        ("Use Ctrl or Alt with any key, or an F-key on its own.".to_string(), "muted")
    };

    let pressed = recorder
        .pressed_until
        .is_some_and(|deadline| deadline > std::time::Instant::now());
    let previewing = recorder_mods_have_any(recorder.held_modifiers) && !recorder.captured_since_modifiers;
    let mut keycaps = row().key("shortcut-recorder-keycaps")
        .items_center()
        .gap(8.0);
    if previewing {
        let preview = shortcut_from_recorder_mods(recorder.held_modifiers);
        let preview_label = crate::keybindings::format_shortcut_label(&preview);
        for (index, label) in split_shortcut_label_for_keycaps(&preview_label).into_iter().enumerate() {
            keycaps = keycaps.child(shortcut_recorder_keycap(
                format!("shortcut-recorder-preview-cap-{index}"),
                label,
                true,
                false,
                k,
                dark,
            ));
        }
        keycaps = keycaps.child(shortcut_recorder_keycap(
            "shortcut-recorder-pending-cap".into(),
            if recorder.numbered { "1–9".into() } else { " ".into() },
            false,
            true,
            k,
            dark,
        ));
    } else if let Some(shortcut) = recorder.recorded.as_ref() {
        let display_label = recorder_shortcut_label(&recorder, shortcut);
        for (index, label) in split_shortcut_label_for_keycaps(&display_label).into_iter().enumerate() {
            keycaps = keycaps.child(shortcut_recorder_keycap(
                format!("shortcut-recorder-cap-{index}"),
                label,
                pressed,
                false,
                k,
                dark,
            ));
        }
    } else {
        keycaps = keycaps.child(
            text("Type a shortcut".to_string())
                .font(type_::BODY)
                .color(k.c.text_faint),
        );
    }

    let well_label = recorder
        .recorded
        .as_ref()
        .map(|shortcut| recorder_shortcut_label(&recorder, shortcut))
        .unwrap_or_else(|| "Type a shortcut".into());

    let mut content = col().key("shortcut-recorder-content")
        .gap(12.0)
        .child(
            row().key("shortcut-recorder-head")
                .w_full()
                .items_center()
                .gap(12.0)
                .child(
                    el().key("shortcut-recorder-icon")
                        .w(36.0)
                        .h(36.0)
                        .center()
                        .radius(9.0)
                        .border(1.0, k.c.border_base)
                        .fill(k.c.layer_02)
                        .child(rune::icon(&rune_theme_opencode::icons::KEYBOARD, 18.0).color(k.c.text_base)),
                )
                .child(
                    col().key("shortcut-recorder-titlecol")
                        .grow(1.0)
                        .gap(2.0)
                        .child(text(title).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
                        .child(text(instructions.to_string()).w(292.0).wrap().font(type_::UI_SM).color(k.c.text_muted)),
                ),
        )
        .child(
            el().key("shortcut-recorder-well")
                .role("group")
                .label(well_label)
                .focusable(true)
                .tab_index(-1)
                .no_focus_ring()
                .w_full()
                .h(88.0)
                .center()
                .radius(12.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                    let should_focus = if let Some(recorder) = &mut s.shortcut_recorder {
                        if recorder.focus_pending {
                            recorder.focus_pending = false;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if should_focus {
                        tx.focus_when_shown("shortcut-recorder-well", false);
                    }
                })
                .child(keycaps),
        )
        .child(shortcut_recorder_status_row(status_body, status_tone, k, dark));

    let reset_label = if confirm_reset { "Reset anyway" } else { "Reset to default" };
    let reset_commands = recorder.commands.clone();
    let reset_button = el().key("shortcut-recorder-reset")
        .role("button")
        .label("Reset shortcut to default")
        .focusable(true)
        .press_on_return()
        .tab_always(true)
        .px(8.0)
        .py(5.0)
        .radius(7.0)
        .child(
            text(reset_label.to_string())
                .font(type_::UI_SM)
                .color(k.c.text_base),
        )
        .disabled(recorder.saving)
        .on_press(move |s: &mut ShellState| {
            if s.shortcut_recorder.as_ref().map(|recorder| recorder.saving).unwrap_or(false) {
                return;
            }
            let confirm = s
                .shortcut_recorder
                .as_ref()
                .map(|recorder| recorder.reset_confirm)
                .unwrap_or(false);
            let takeovers = shortcut_reset_takeovers_for_commands(s, &reset_commands);
            if !takeovers.is_empty() && !confirm {
                if let Some(recorder) = &mut s.shortcut_recorder {
                    recorder.reset_confirm = true;
                }
                return;
            }
            let mut edits = Vec::new();
            for takeover in takeovers {
                if let Some(encoded) = crate::keybindings::encode_keybinding_rule(&takeover) {
                    edits.push(serde_json::json!({ "type": "remove", "rule": encoded }));
                }
            }
            for command in &reset_commands {
                edits.push(serde_json::json!({ "type": "reset", "command": command }));
            }
            freeze_shortcut_recorder_for_save(s);
            crate::commands::send(crate::commands::ShellCommand::EditKeybindings(edits));
        });

    let can_save = valid && !recorder.saving;
    let mut actions = row().key("shortcut-recorder-actions")
        .w_full()
        .items_center()
        .gap(8.0);
    if can_reset {
        actions = actions.child(reset_button);
    }
    actions = actions
        .child(el().key("shortcut-recorder-actions-spacer").grow(1.0))
        .child(
            el().key("shortcut-recorder-cancel")
                .role("button")
                .label("Cancel")
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .px(12.0)
                .py(5.0)
                .radius(7.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .child(text("Cancel".to_string()).font(type_::LABEL).color(k.c.text_base))
                .disabled(recorder.saving)
                .on_press(|s: &mut ShellState| {
                    if !s.shortcut_recorder.as_ref().map(|recorder| recorder.saving).unwrap_or(false) {
                        s.shortcut_recorder = None;
                    }
                }),
        )
        .child(
            el().key("shortcut-recorder-save")
                .role("button")
                .label("Save shortcut")
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .px(12.0)
                .py(5.0)
                .radius(7.0)
                .fill(if can_save { k.c.text_accent } else { k.c.layer_02 })
                .child(
                    text("Save".to_string())
                        .font(type_::LABEL)
                        .color(if can_save { crate::theme::c("#ffffff") } else { k.c.text_faint }),
                )
                .disabled(!can_save)
                .on_press(|s: &mut ShellState| {
                    let _ = submit_shortcut_recorder(s);
                }),
        );
    content = content.child(actions);

    let card = motion::dialog_pop_motion(
        content
            .key("shortcut-recorder-card")
            .w(380.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(16.0)
            .pt(16.0)
            .pb(12.0),
    );
    let x = ((win_w - 380.0) * 0.5).max(16.0);
    let y = ((win_h - 280.0) * 0.38).max(48.0);
    el().key("shortcut-recorder-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("shortcut-recorder-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

fn feedback_dialog_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.feedback_open {
        return el().key("feedback-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let details_empty = s.feedback_input.text.trim().is_empty();
    let can_submit = !details_empty && !s.feedback_sending;
    let sending = s.feedback_sending;
    let close_label = if sending { "Close unavailable while sending" } else { "Close feedback" };

    let mut categories = row().key("feedback-categories")
        .label("Feedback category")
        .w_full()
        .gap(6.0)
        .items_center();
    for &(value, label, _) in feedback_categories() {
        let selected = s.feedback_category.as_deref() == Some(value);
        let pill_text_color = if selected { k.c.text_base } else { k.c.text_muted };
        categories = categories.child(
            el().key(format!("feedback-category-{value}"))
                .role("button")
                .label(format!("{}{label}", if selected { "Remove category " } else { "Choose category " }))
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .checked(selected)
                .px(12.0)
                .py(5.0)
                .radius(999.0)
                .border(1.0, if selected { k.c.border_strong } else { k.c.border_base })
                .fill(if selected { k.c.layer_02 } else { k.c.layer_01 })
                .disabled(sending)
                .opacity(if sending { 0.45 } else { 1.0 })
                .child(
                    row().key(format!("feedback-category-{value}-inner"))
                        .gap(5.0)
                        .items_center()
                        .child(text(if selected { "−" } else { "+" }).font(type_::LABEL).color(pill_text_color))
                        .child(text(label).font(type_::LABEL).color(pill_text_color)),
                )
                .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                    if s.feedback_sending {
                        return;
                    }
                    if s.feedback_category.as_deref() == Some(value) {
                        s.feedback_category = None;
                    } else {
                        s.feedback_category = Some(value.to_string());
                    }
                    // upstream prevents the mouse-down default so the caret stays in the
                    // details textarea; Rune focuses the pill first, so pointer activations
                    // immediately return focus here. Keyboard activation keeps its focus.
                    if tx.press_point().is_some() {
                        tx.focus("feedback-details-input", false);
                    }
                }),
        );
    }

    let details_input = rune::text_input(&s.feedback_input, type_::LABEL)
        .key("feedback-details-input")
        .w_full()
        .h(s.feedback_details_height)
        .label("Feedback details")
        .placeholder("Share details (required)", k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .disabled(sending)
        .on_edit(|s: &mut ShellState| &mut s.feedback_input)
        .on_input_change(|s: &mut ShellState, _tx: &mut rune::Tx| {
            cap_feedback_details(s);
        })
        .on_input_key(|s: &mut ShellState, ev: &rune::KeyEvent, _tx: &mut rune::Tx| {
            if ev.key == rune::Key::Escape {
                close_feedback_dialog(s);
                return true;
            }
            false
        });

    let submit_label = if sending { "Sending…" } else { "Submit" };
    let close_button: El = if sending {
        el().key("feedback-close-hidden").w(0.0).h(0.0)
    } else {
        el().key("feedback-close")
            .role("button")
            .label(close_label)
            .focusable(true)
            .press_on_return()
            .tab_always(true)
            .size(28.0, 28.0)
            .radius(7.0)
            .items_center()
            .justify_center()
            .child(text("×").font(rune::TextStyle::new(17.0, 400.0)).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| close_feedback_dialog(s))
    };
    let submit_content: El = if sending {
        row().key("feedback-submit-content")
            .gap(6.0)
            .items_center()
            .child(motion::spin_stepped(
                rune::icon(&crate::central_icons::CI_LOADING_CIRCLE, 12.0)
                    .color(crate::theme::c("#ffffff")),
            ))
            .child(text(submit_label).font(type_::LABEL).color(crate::theme::c("#ffffff")))
            .into()
    } else {
        text(submit_label).font(type_::LABEL).color(crate::theme::c("#ffffff")).into()
    };
    let card = motion::dialog_pop_motion(
        col().key("feedback-card")
            .w(576.0)
            .radius(16.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(24.0)
            .py(20.0)
            .gap(14.0),
    )
        .modal(true, |s: &mut ShellState| close_feedback_dialog(s))
        .child(
            row().key("feedback-header")
                .w_full()
                .items_center()
                .child(
                    text("Share feedback".to_string())
                        .font(rune::TextStyle::new(20.0, 500.0))
                        .color(k.c.text_base),
                )
                .child(el().key("feedback-header-spacer").grow(1.0))
                .child(close_button),
        )
        .child(categories)
        .child(
            el().key("feedback-details-shell")
                .w_full()
                .radius(10.0)
                .border(1.0, k.c.border_base)
                .fill(k.c.layer_02)
                .px(10.0)
                .py(8.0)
                .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                    if s.feedback_focus_pending {
                        s.feedback_focus_pending = false;
                        tx.focus_when_shown("feedback-details-input", false);
                    }
                })
                .child(details_input)
                .child(
                    el().key("feedback-details-resize")
                        .pin(None, None, Some(0.0), Some(0.0))
                        .size(16.0, 16.0)
                        .cursor(rune::Cursor::ResizeNwse)
                        .on_drag(|s: &mut ShellState, drag: &mut rune::Drag, _tx| {
                            if drag.phase == rune::Phase::Down {
                                drag.data = s.feedback_details_height;
                            }
                            let start = if drag.phase == rune::Phase::Down {
                                s.feedback_details_height
                            } else {
                                drag.data
                            };
                            s.feedback_details_height = (start + drag.dy).clamp(64.0, 360.0);
                        }),
                ),
        )
        .child(
            text("Diagnostics include app version, OS, provider/model, modes, and session state — never prompts, messages, paths, or logs.".to_string())
                .font(type_::LABEL)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        )
        .child(
            el().key("feedback-submit")
                .role("button")
                .label(submit_label)
                .focusable(can_submit)
                .press_on_return()
                .tab_always(true)
                .w_full()
                .h(36.0)
                .radius(8.0)
                .fill(k.c.text_accent)
                .items_center()
                .justify_center()
                .disabled(!can_submit)
                .opacity(if can_submit { 1.0 } else { 0.45 })
                .child(submit_content)
                .on_press(|s: &mut ShellState| submit_feedback_dialog(s)),
        );

    let x = ((win_w - 576.0) * 0.5).max(16.0);
    let y = ((win_h - 430.0) * 0.32).max(40.0);
    el().key("feedback-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("feedback-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

fn shortcut_reset_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.shortcut_reset_all_confirm {
        return el().key("shortcut-reset-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let card = motion::dialog_pop_motion(
        col().key("shortcut-reset-card")
            .w(440.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(12.0),
    )
        .child(text("Reset all shortcuts to their defaults?".to_string()).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(
            text("Every shortcut you changed, added, or removed goes back to what Synara ships with. Project script shortcuts are kept.".to_string())
                .wrap()
                .font(type_::LABEL)
                .color(k.c.text_muted),
        )
        .child(
            row().key("shortcut-reset-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("shortcut-reset-spacer").grow(1.0))
                .child(
                    el().key("shortcut-reset-cancel")
                        .role("button")
                        .label("No")
                        .focusable(true)
                        .press_on_return()
                        .tab_always(true)
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("No".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.shortcut_reset_all_confirm = false;
                            s.shortcut_reset_focus_pending = false;
                        }),
                )
                .child(
                    el().key("shortcut-reset-confirm")
                        .role("button")
                        .label("Yes")
                        .focusable(true)
                        .press_on_return()
                        .tab_always(true)
                        .default_button()
                        .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                            if s.shortcut_reset_focus_pending {
                                s.shortcut_reset_focus_pending = false;
                                tx.focus_when_shown("shortcut-reset-confirm", false);
                            }
                        })
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(k.c.text_accent)
                        .child(text("Yes".to_string()).font(type_::LABEL).color(crate::theme::c("#ffffff")))
                        .on_press(|s: &mut ShellState| {
                            s.shortcut_reset_all_confirm = false;
                            s.shortcut_reset_focus_pending = false;
                            crate::commands::send(crate::commands::ShellCommand::EditKeybindings(vec![
                                serde_json::json!({ "type": "reset" }),
                            ]));
                        }),
                ),
        );
    let x = ((win_w - 440.0) * 0.5).max(24.0);
    let y = ((win_h - 220.0) * 0.38).max(48.0);
    el().key("shortcut-reset-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("shortcut-reset-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

fn settings_restore_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    if !s.settings_restore_confirm {
        return el().key("settings-restore-none").w(0.0).h(0.0).into();
    }
    let labels = settings_restore_changed_labels(s);
    if labels.is_empty() {
        return el().key("settings-restore-none").w(0.0).h(0.0).into();
    }
    let dark = s.ui_dark_theme();
    let body = format!("This will reset: {}.", labels.join(", "));
    let card = motion::dialog_pop_motion(
        col().key("settings-restore-card")
            .w(440.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(12.0),
    )
        .child(text("Restore default settings?".to_string()).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(text(body).wrap().font(type_::LABEL).color(k.c.text_muted))
        .child(
            row().key("settings-restore-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("settings-restore-spacer").grow(1.0))
                .child(
                    el().key("settings-restore-cancel")
                        .role("button")
                        .label("No")
                        .focusable(true)
                        .press_on_return()
                        .tab_always(true)
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("No".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.settings_restore_confirm = false;
                        }),
                )
                .child(
                    el().key("settings-restore-confirm")
                        .role("button")
                        .label("Yes")
                        .focusable(true)
                        .press_on_return()
                        .tab_always(true)
                        .default_button()
                        .on_layout_tx(|s: &mut ShellState, _rect, tx: &mut rune::Tx| {
                            if s.settings_restore_focus_pending {
                                s.settings_restore_focus_pending = false;
                                tx.focus_when_shown("settings-restore-confirm", false);
                            }
                        })
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(k.c.text_accent)
                        .child(text("Yes".to_string()).font(type_::LABEL).color(crate::theme::c("#ffffff")))
                        .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
                            restore_default_settings(s);
                            tx.set_color_scheme(rune::ColorScheme::System);
                        }),
                ),
        );
    let x = ((win_w - 440.0) * 0.5).max(24.0);
    let y = ((win_h - 220.0) * 0.38).max(48.0);
    el().key("settings-restore-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("settings-restore-pos")
                .pin(Some(x), Some(y), None, None)
                .child(card),
        )
        .into()
}

fn terminal_close_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let Some((thread_id, terminal_id)) = s.terminal_close_confirm.clone() else {
        return el().key("terminal-close-none").w(0.0).h(0.0).into();
    };
    let workspace = s.terminal_workspace_for(&thread_id);
    let terminal_title = workspace
        .terminal_labels_by_id
        .get(&terminal_id)
        .map(String::as_str)
        .filter(|label| !label.trim().is_empty())
        .unwrap_or("Terminal");
    let will_delete_thread = workspace.entry_point == "terminal"
        && workspace.terminal_ids.len() <= 1
        && s.messages.is_empty();
    let body = if will_delete_thread {
        "This permanently clears the terminal history for this tab and deletes the empty terminal thread."
    } else {
        "This permanently clears the terminal history for this tab."
    };
    let confirm_thread = thread_id.clone();
    let confirm_terminal = terminal_id.clone();
    let dark = s.ui_dark_theme();
    let card = motion::dialog_pop_motion(
        col().key("terminal-close-card")
            .w(400.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(10.0),
    )
        .child(text(format!("Close terminal \"{terminal_title}\"?")).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(text(body.to_string()).font(type_::LABEL).color(k.c.text_muted))
        .child(
            row().key("terminal-close-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("terminal-close-spacer").grow(1.0))
                .child(
                    el().key("terminal-close-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("Cancel".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.terminal_close_confirm = None;
                        }),
                )
                .child(
                    el().key("terminal-close-confirm")
                        .role("button")
                        .label("Close terminal")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(crate::theme::c("#e5484d"))
                        .child(text("Close".to_string()).font(type_::LABEL).color(crate::theme::c("#ffffff")))
                        .on_press(move |s: &mut ShellState| {
                            s.terminal_close_confirm = None;
                            crate::commands::send(crate::commands::ShellCommand::TerminalCloseTarget(
                                true,
                                confirm_thread.clone(),
                                confirm_terminal.clone(),
                            ));
                        }),
                ),
        );
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    el().key("terminal-close-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("terminal-close-pos")
                .pin(Some(400.0 + x_shift), Some(320.0 + y_shift), None, None)
                .child(card),
        )
        .into()
}

fn automation_delete_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let Some(id) = &s.automation_delete_confirm else {
        return el().key("automation-delete-none").w(0.0).h(0.0).into();
    };
    let dark = s.ui_dark_theme();
    let name = s.automations.iter().find(|a| a.id == *id).map(|a| a.name.clone()).unwrap_or_default();
    let delete_id = id.clone();
    let card = motion::dialog_pop_motion(
        col().key("automation-delete-card")
            .w(400.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(16.0),
    )
        .child(text(format!("Delete \u{201c}{name}\u{201d}?")).font(rune::TextStyle::new(15.0, 500.0)).color(k.c.text_base))
        .child(
            row().key("automation-delete-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("automation-delete-spacer").grow(1.0))
                .child(
                    el().key("automation-delete-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(text("Cancel".to_string()).font(type_::LABEL).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.automation_delete_confirm = None;
                        }),
                )
                .child(
                    el().key("automation-delete-confirm")
                        .role("button")
                        .label("Delete")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(crate::theme::c("#e5484d"))
                        .child(text("Delete".to_string()).font(type_::LABEL).color(crate::theme::c("#ffffff")))
                        .on_press(move |s: &mut ShellState| {
                            s.automation_delete_confirm = None;
                            crate::commands::send(crate::commands::ShellCommand::DeleteAutomation(delete_id.clone()));
                        }),
                ),
        );
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    el().key("automation-delete-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .child(
            el().key("automation-delete-pos")
                .pin(Some(400.0 + x_shift), Some(320.0 + y_shift), None, None)
                .child(card),
        )
        .into()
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
                        .font(type_::LABEL)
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
                                .child(text("Not now".to_string()).font(type_::LABEL).color(k.c.text_base))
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
                                .child(text("Create your first mate".to_string()).font(type_::LABEL).color(k.c.bg_base))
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
    sync_runtime_system_dark(cx.system_dark());
    let win_w = cx.window_size().0;
    let win_h = cx.window_size().1;
    let mut k = rune_theme_opencode::kit(s.ui_dark_theme()).clone();
    if s.ui_dark_theme() {
        // Align kit tokens to exact Electron Emanuele-web04/synara dark RGBs
        // (#111111 inner canvas, #141414 elevated card, #1d1d1d chrome/pill, #ffffff12 border).
        static DARK_KIT: std::sync::OnceLock<[Color; 6]> = std::sync::OnceLock::new();
        let [bg, l1, l2, border, muted, faint] = *DARK_KIT.get_or_init(|| [
            crate::theme::c("#111111"),
            crate::theme::c("#141414"),
            crate::theme::c("#1d1d1d"),
            crate::theme::c("#ffffff12"),
            crate::theme::c("#8a8a8a"),
            crate::theme::c("#5e5e5e"),
        ]);
        k.c.bg_base = bg;
        k.c.layer_01 = l1;
        k.c.layer_02 = l2;
        k.c.border_base = border;
        k.c.text_muted = muted;
        k.c.text_faint = faint;
    }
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
    if !(s.surface == "chat" && s.selected_thread.is_none()) {
        release_hero_cache();
    }
    // Only build overlays that are actually open instead of allocating 19 empty overlay trees per frame.
    let mut overlays: Vec<El> = Vec::new();
    let th = crate::theme::of(s.ui_dark_theme());
    if s.picker_open {
        overlays.push(picker::picker_overlay(s, &th, &k));
    }
    let trimmed_prompt = s.prompt.text.trim_start();
    if trimmed_prompt.starts_with('/') && !trimmed_prompt.contains([' ', '\n']) {
        overlays.push(composer::slash_overlay(s, &th, &k));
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
    if s.default_account_menu_open {
        overlays.push(default_account_menu_overlay(s, &k));
    }
    if s.extras_menu_open {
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
    if s.rename_thread.is_some() {
        overlays.push(rename_overlay(s, &k));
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

fn dock_panel(s: &ShellState, k: &Kit) -> El {
    // upstream right dock: a tab strip of open panes over the active pane body.
    let (dock_thread, dock_terminal) = s.dock_terminal_key();
    let dock_output = s.terminal_output_for(&dock_thread, &dock_terminal);
    let dock_terminal_running = s.terminal_key_running(&dock_thread, &dock_terminal);
    let mut tabs = row().key("dock-tabs")
        .w_full()
        .px(8.0)
        .py(5.0)
        .gap(2.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base);
    for pane in &s.dock_panes {
        let active = s.dock_active == *pane;
        let pname = pane.clone();
        let label = dock_pane_label(pane);
        let mut tab_row = row().key(format!("dock-tab-{pane}"))
            .role("button")
            .label(label)
            .px(8.0)
            .py(4.0)
            .gap(5.0)
            .items_center()
            .justify_center()
            .radius(6.0);
        if pane == "terminal" && dock_terminal_running {
            tab_row = tab_row.child(motion::terminal_pulse(
                el().key("dock-term-running-dot")
                    .size(6.0, 6.0)
                    .radius(3.0)
                    .fill(crate::theme::c("#22c55e")),
            ));
        }
        let mut tab = motion::interactive_row(
            tab_row.child(
                text(label.to_string())
                    .font(type_::LABEL)
                    .color(if active { k.c.text_base } else { k.c.text_muted }),
            ),
            k.c.layer_02,
        );
        if active {
            tab = tab.fill(k.c.layer_02);
        }
        tabs = tabs.child(tab.on_press(move |s: &mut ShellState| {
            s.dock_active = pname.clone();
            if pname == "terminal" {
                let (thread_id, terminal_id) = s.dock_terminal_key();
                if !s.terminal_key_running(&thread_id, &terminal_id) {
                    crate::commands::send(crate::commands::ShellCommand::TerminalOpen(false));
                }
            }
            if pname == "sidechat" {
                open_latest_sidechat_for_thread(s);
            }
        }));
    }
    tabs = tabs.child(el().key("dock-tabs-spacer").grow(1.0)).child(
        el().key("dock-add")
            .role("button")
            .label("Add panel")
            .px(6.0)
            .py(3.0)
            .radius(5.0)
            .child(text("+".to_string()).font(type_::LABEL).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| {
                // cycle through panes not yet open, matching upstream add-panel order.
                for cand in ["terminal", "browser", "mods", "explorer", "sidechat", "device"] {
                    if !s.dock_panes.iter().any(|p| p == cand) {
                        s.dock_panes.push(cand.to_string());
                        s.dock_active = cand.to_string();
                        if cand == "terminal" {
                            let (thread_id, terminal_id) = s.dock_terminal_key();
                            if !s.terminal_key_running(&thread_id, &terminal_id) {
                                crate::commands::send(crate::commands::ShellCommand::TerminalOpen(false));
                            }
                        }
                        if cand == "sidechat" {
                            open_latest_sidechat_for_thread(s);
                        }
                        break;
                    }
                }
            }),
    ).child(
        el().key("dock-close")
            .role("button")
            .label("Close panel")
            .px(6.0)
            .py(3.0)
            .radius(5.0)
            .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| {
                let active = s.dock_active.clone();
                s.dock_panes.retain(|p| p != &active);
                s.dock_active = s.dock_panes.last().cloned().unwrap_or_default();
            }),
    );
    let dock_w = if s.dock_active == "device" { 614.0 } else { 440.0 };
    let dock_bg = if s.ui_dark_theme() { crate::theme::c("#141515") } else { k.c.layer_01 };
    col().key("dock")
        .w(dock_w)
        .h_full()
        .fill(dock_bg)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_base)
        .child(tabs)
        .child(dock_pane_body(&s.dock_active, k, dock_terminal_running, dock_output, s, &dock_thread, &dock_terminal))
        .into()
}

fn send_terminal_target_data(thread_id: &str, terminal_id: &str, data: String) {
    crate::commands::send(crate::commands::ShellCommand::TerminalWriteTarget(
        thread_id.to_string(),
        terminal_id.to_string(),
        data,
    ));
}

fn schedule_terminal_backend_resize(s: &mut ShellState, key: &str, cols: u16, rows: u16) {
    let generation = {
        let emulator = s.terminal_emulator_mut(key);
        if emulator.pending_backend_size == Some((cols, rows))
            || emulator.sent_backend_size == Some((cols, rows))
        {
            return;
        }
        emulator.resize_generation = emulator.resize_generation.wrapping_add(1).max(1);
        emulator.pending_backend_size = Some((cols, rows));
        emulator.resize_generation
    };
    let key = key.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(
            crate::terminal_emulator::TERMINAL_RESIZE_DEBOUNCE_MS,
        ));
        crate::commands::send(crate::commands::ShellCommand::TerminalResize(
            key, cols, rows, generation,
        ));
    });
}

fn apply_terminal_font_metrics(s: &mut ShellState) -> bool {
    if !s
        .terminal_emulators
        .values()
        .any(|emulator| emulator.layout_pixels.is_some())
    {
        return false;
    }
    let family_stack = crate::terminal_emulator::effective_terminal_family_stack(
        &s.terminal_font_family_input.text,
    );
    let font = rune::TextStyle::new(
        crate::terminal_emulator::normalize_terminal_font_size(Some(s.terminal_font_size_px)) as f32,
        crate::terminal_emulator::TERMINAL_FONT_WEIGHT,
    )
    .family(rune::Family::SystemMono);
    let metrics = crate::terminal_emulator::measure_terminal_metrics(font, Some(&family_stack));
    let running_keys = &s.terminal_running;
    let mut resized = Vec::new();
    for (key, emulator) in s.terminal_emulators.iter_mut() {
        let Some((width, height)) = emulator.layout_pixels else {
            continue;
        };
        let fitted = emulator.note_layout(width, height, metrics);
        let reconcile_running = running_keys.contains(key)
            && emulator.sent_backend_size != emulator.layout_size;
        if fitted.is_some() || reconcile_running {
            if let Some((cols, rows)) = emulator.layout_size {
                resized.push((key.clone(), cols, rows));
            }
        }
    }
    let changed = !resized.is_empty();
    for (key, cols, rows) in resized {
        schedule_terminal_backend_resize(s, &key, cols, rows);
    }
    changed
}

fn terminal_viewport_top(emulator: &crate::terminal_emulator::TerminalEmulator) -> usize {
    emulator
        .screen()
        .scrollback_len()
        .saturating_sub(emulator.scrollback_offset)
}

fn choose_terminal_match(
    matches: &[crate::terminal_emulator::TerminalSearchMatch],
    viewport_top: usize,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    Some(
        matches
            .iter()
            .position(|found| found.end_row >= viewport_top)
            .unwrap_or(0),
    )
}

fn refresh_terminal_search(s: &mut ShellState, key: &str, force: bool) -> bool {
    let (open, query, case_sensitive, cache_query, cache_case, cache_rev, previous_active) = {
        let Some(search) = s.terminal_searches.get(key) else {
            return false;
        };
        (
            search.open,
            search.input.text.clone(),
            search.case_sensitive,
            search.cache_query.clone(),
            search.cache_case_sensitive,
            search.cache_output_rev,
            search.active_match,
        )
    };
    if !open {
        return false;
    }
    let output_rev = s.terminal_output_rev;
    if !force
        && query == cache_query
        && case_sensitive == cache_case
        && output_rev == cache_rev
    {
        return false;
    }
    let search_criteria_changed = query != cache_query || case_sensitive != cache_case;
    if query.is_empty() {
        let search = s.terminal_searches.entry(key.to_string()).or_default();
        let changed = !search.matches.is_empty()
            || search.active_match.is_some()
            || search.cache_output_rev != output_rev
            || !search.cache_query.is_empty();
        search.matches.clear();
        search.active_match = None;
        search.cache_query.clear();
        search.cache_case_sensitive = case_sensitive;
        search.cache_output_rev = output_rev;
        search.pending_due_clock = 0.0;
        return changed;
    }
    let (rows, viewport_top) = s
        .terminal_emulators
        .get(key)
        .map(|emulator| {
            (
                crate::terminal_emulator::terminal_logical_rows(emulator),
                terminal_viewport_top(emulator),
            )
        })
        .unwrap_or_else(|| (Vec::new(), 0));
    let matches = crate::terminal_emulator::search_terminal_logical_rows(
        &rows,
        &query,
        case_sensitive,
    );
    let active = if search_criteria_changed {
        choose_terminal_match(&matches, viewport_top)
    } else {
        previous_active.filter(|index| *index < matches.len())
    };
    let search = s.terminal_searches.entry(key.to_string()).or_default();
    let changed = search.matches != matches
        || search.active_match != active
        || search.cache_query != query
        || search.cache_case_sensitive != case_sensitive
        || search.cache_output_rev != output_rev
        || search.pending_due_clock != 0.0;
    search.matches = matches;
    search.active_match = active;
    search.cache_query = query;
    search.cache_case_sensitive = case_sensitive;
    search.cache_output_rev = output_rev;
    search.pending_due_clock = 0.0;
    if search_criteria_changed {
        if let Some(index) = active {
            let row = search.matches[index].start_row;
            if let Some(emulator) = s.terminal_emulators.get_mut(key) {
                reveal_terminal_match(emulator, row);
            }
        }
    }
    changed
}

fn schedule_terminal_search_refresh(s: &mut ShellState, key: &str, tx: &mut rune::Tx) {
    let due = tx.clock() + 0.09;
    s.terminal_searches
        .entry(key.to_string())
        .or_default()
        .pending_due_clock = due;
    tx.wake_after(std::time::Duration::from_millis(90));
}

fn terminal_search_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let keys: Vec<String> = s.terminal_searches.keys().cloned().collect();
    let mut changed = false;
    let mut next_due: Option<f64> = None;
    for key in keys {
        let due = s
            .terminal_searches
            .get(&key)
            .map(|search| search.pending_due_clock)
            .unwrap_or(0.0);
        if due > 0.0 {
            if due <= clock {
                changed |= refresh_terminal_search(s, &key, false);
            } else {
                next_due = Some(next_due.map_or(due, |current| current.min(due)));
            }
            continue;
        }
        let needs_output_refresh = s
            .terminal_searches
            .get(&key)
            .map(|search| {
                search.open
                    && !search.input.text.is_empty()
                    && search.cache_output_rev != s.terminal_output_rev
            })
            .unwrap_or(false);
        if needs_output_refresh {
            changed |= refresh_terminal_search(s, &key, false);
        }
    }
    if let Some(due) = next_due {
        tx.wake_after(std::time::Duration::from_secs_f64((due - clock).max(0.0)));
    }
    changed
}

fn reveal_terminal_match(
    emulator: &mut crate::terminal_emulator::TerminalEmulator,
    row: usize,
) {
    let scrollback = emulator.screen().scrollback_len();
    let (rows, _) = emulator.size();
    let rows = rows as usize;
    let top = scrollback.saturating_sub(emulator.scrollback_offset);
    if row < top {
        emulator.scrollback_offset = scrollback.saturating_sub(row);
    } else if row >= top + rows {
        emulator.scrollback_offset = scrollback.saturating_sub(row + 1 - rows);
    }
    emulator.scrollback_offset = emulator.scrollback_offset.min(scrollback);
}

fn terminal_search_activate(s: &mut ShellState, key: &str, next: bool) {
    refresh_terminal_search(s, key, true);
    let Some((new_active, row)) = ({
        let Some(search) = s.terminal_searches.get(key) else {
            return;
        };
        if search.matches.is_empty() {
            None
        } else {
            let len = search.matches.len();
            let current = search.active_match.unwrap_or(if next { len - 1 } else { 0 });
            let new_active = if next {
                (current + 1) % len
            } else {
                (current + len - 1) % len
            };
            Some((new_active, search.matches[new_active].start_row))
        }
    }) else {
        return;
    };
    if let Some(search) = s.terminal_searches.get_mut(key) {
        search.active_match = Some(new_active);
    }
    if let Some(emulator) = s.terminal_emulators.get_mut(key) {
        reveal_terminal_match(emulator, row);
    }
}

fn open_terminal_search(s: &mut ShellState, key: &str, input_key: &str, tx: &mut rune::Tx) {
    let search = s.terminal_searches.entry(key.to_string()).or_default();
    search.open = true;
    tx.focus(input_key, false);
    tx.select_all_text(input_key);
}

fn close_terminal_search(s: &mut ShellState, key: &str) {
    let search = s.terminal_searches.entry(key.to_string()).or_default();
    search.open = false;
    search.input.amend_text("");
    search.matches.clear();
    search.active_match = None;
    search.cache_query.clear();
    search.pending_due_clock = 0.0;
}

static TERMINAL_CHEVRON_UP_ICON: rune::Icon = rune::Icon {
    name: "terminal-chevron-up",
    view: 16.0,
    body: r#"<path d="M4.5 9.5L8 6.5L11.5 9.5" stroke-linecap="round" stroke-linejoin="round" stroke="currentColor"/>"#,
};

fn terminal_search_overlay(
    k: &Kit,
    s: &ShellState,
    terminal_input_key: &str,
    storage_key: &str,
) -> El {
    let search_input_key = format!("{terminal_input_key}-search-input");
    let Some(search) = s.terminal_searches.get(storage_key).filter(|search| search.open) else {
        return el().key(format!("{terminal_input_key}-search-hidden")).w(0.0).h(0.0);
    };
    let edit_key = storage_key.to_string();
    let change_key = storage_key.to_string();
    let submit_key = storage_key.to_string();
    let escape_key = storage_key.to_string();
    let escape_focus_key = terminal_input_key.to_string();
    let case_key = storage_key.to_string();
    let previous_key = storage_key.to_string();
    let next_key = storage_key.to_string();
    let close_key = storage_key.to_string();
    let close_focus_key = terminal_input_key.to_string();
    let input = rune::text_input(&search.input, type_::LABEL)
        .key(search_input_key.clone())
        .single_line()
        .w(112.0)
        .h(24.0)
        .label("Find in terminal")
        .placeholder("Find", k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
        .on_edit(move |s: &mut ShellState| {
            &mut s.terminal_searches.entry(edit_key.clone()).or_default().input
        })
        .on_input_change(move |s: &mut ShellState, tx: &mut rune::Tx| {
            schedule_terminal_search_refresh(s, &change_key, tx);
        })
        .on_submit(move |s: &mut ShellState, tx: &mut rune::Tx| {
            terminal_search_activate(s, &submit_key, !tx.mods().shift);
        })
        // Focused text inputs bypass the ordinary `on_key` path in Rune; input-specific
        // keys must be intercepted here for Escape and Shift+Enter to reach the search bar.
        .on_input_key(move |s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx| {
            if ev.key == rune::Key::Escape {
                close_terminal_search(s, &escape_key);
                tx.focus(&escape_focus_key, false);
                return true;
            }
            if ev.key == rune::Key::Enter && !ev.mods.ctrl && !ev.mods.alt && !ev.mods.logo {
                terminal_search_activate(s, &escape_key, !ev.mods.shift);
                return true;
            }
            false
        });
    let mut bar = row().key(format!("{terminal_input_key}-search"))
        .pin(None, Some(4.0), Some(4.0), None)
        .items_center()
        .pl(8.0)
        .pr(2.0)
        .radius(8.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .shadow(1.0, 3.0, Color::BLACK.alpha(0.16))
        .child(input);
    if !search.input.text.is_empty()
        && search.cache_query == search.input.text
        && search.pending_due_clock == 0.0
        && search.matches.is_empty()
    {
        bar = bar.child(
            text("No results".to_string())
                .font(type_::UI_XS)
                .color(k.c.text_muted)
                .px(4.0),
        );
    }
    bar = bar.child(
        row().key(format!("{terminal_input_key}-search-case"))
            .role("button")
            .label("Toggle case sensitivity")
            .checked(search.case_sensitive)
            .keeps_text_selection()
            .w(24.0)
            .h(24.0)
            .items_center()
            .justify_center()
            .radius(5.0)
            .fill(if search.case_sensitive { k.c.layer_02 } else { Color::TRANSPARENT })
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                let search = s.terminal_searches.entry(case_key.clone()).or_default();
                search.case_sensitive = !search.case_sensitive;
                schedule_terminal_search_refresh(s, &case_key, tx);
            })
            .child(text("Aa".to_string()).font(rune::TextStyle::new(11.0, 700.0)).color(if search.case_sensitive { k.c.text_base } else { k.c.text_muted })),
    );
    for (suffix, label, previous, icon) in [
        ("previous", "Previous match (Shift+Enter)", true, &TERMINAL_CHEVRON_UP_ICON),
        ("next", "Next match (Enter)", false, &rune_theme_opencode::icons::CHEVRON_DOWN),
    ] {
        let action_key = if previous { previous_key.clone() } else { next_key.clone() };
        bar = bar.child(
            row().key(format!("{terminal_input_key}-search-{suffix}"))
                .role("button")
                .label(label)
                .keeps_text_selection()
                .w(24.0)
                .h(24.0)
                .items_center()
                .justify_center()
                .radius(5.0)
                .on_press(move |s: &mut ShellState| {
                    terminal_search_activate(s, &action_key, !previous);
                })
                .child(rune::icon(icon, 14.0).color(k.c.text_muted)),
        );
    }
    bar.child(
        row().key(format!("{terminal_input_key}-search-close"))
            .role("button")
            .label("Close search (Escape)")
            .w(24.0)
            .h(24.0)
            .items_center()
            .justify_center()
            .radius(5.0)
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                close_terminal_search(s, &close_key);
                tx.focus(&close_focus_key, false);
            })
            .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 13.0).color(k.c.text_muted)),
    )
    .into()
}

fn terminal_search_highlight_layers(
    s: &ShellState,
    storage_key: &str,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Vec<El> {
    let Some(search) = s.terminal_searches.get(storage_key).filter(|search| search.open) else {
        return Vec::new();
    };
    if search.matches.is_empty() {
        return Vec::new();
    }
    let Some(emulator) = s.terminal_emulators.get(storage_key) else {
        return Vec::new();
    };
    let (rows, cols) = emulator.size();
    let rows = rows as usize;
    let cols = cols as usize;
    let scrollback = emulator.screen().scrollback_len();
    let top = scrollback.saturating_sub(emulator.scrollback_offset);
    let bottom = top + rows;
    let match_bg = crate::terminal_emulator::rgb((0x51, 0x5c, 0x6a));
    let match_border = crate::terminal_emulator::rgb((0x74, 0x87, 0x9f));
    let active_border = crate::terminal_emulator::rgb((0xff, 0xd3, 0x3d));
    let mut layers = Vec::new();
    for (index, found) in search.matches.iter().enumerate() {
        let first = found.start_row.max(top);
        let last = found.end_row.min(bottom.saturating_sub(1));
        if found.end_row < top || found.start_row >= bottom || first > last {
            continue;
        }
        let active = search.active_match == Some(index);
        for logical_row in first..=last {
            let start_col = if logical_row == found.start_row {
                found.start_col
            } else {
                0
            };
            let end_col = if logical_row == found.end_row {
                found.end_col
            } else {
                cols
            };
            if end_col <= start_col {
                continue;
            }
            let visual_row = logical_row.saturating_sub(top);
            let x = 10.0 + start_col as f32 * metrics.cell_width;
            let y = 8.0 + visual_row as f32 * metrics.cell_height;
            let width = (end_col - start_col) as f32 * metrics.cell_width;
            layers.push(
                el().key(format!(
                    "{storage_key}-search-match-{index}-{logical_row}"
                ))
                .pin(Some(x), Some(y), None, None)
                .w(width.max(1.0))
                .h(metrics.cell_height)
                .fill(match_bg)
                .border(1.0, if active { active_border } else { match_border }),
            );
        }
    }
    layers
}

#[cfg(test)]
fn terminal_link_activation_at(
    s: &ShellState,
    key: &str,
    x: f32,
    y: f32,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Option<crate::terminal_emulator::TerminalLinkMatch> {
    if x < 10.0 || y < 8.0 {
        return None;
    }
    let emulator = s.terminal_emulators.get(key)?;
    let col = ((x - 10.0) / metrics.cell_width).floor() as usize;
    let visual_row = ((y - 8.0) / metrics.cell_height).floor() as usize;
    let row = terminal_viewport_top(emulator) + visual_row;
    let rows = crate::terminal_emulator::terminal_logical_rows(emulator);
    crate::terminal_emulator::extract_terminal_logical_links(&rows)
        .into_iter()
        .find(|link| crate::terminal_emulator::terminal_link_hit(link, row, col))
}

fn terminal_link_activation_modifier(tx: &rune::Tx) -> bool {
    let mods = tx.mods();
    if cfg!(target_os = "macos") {
        mods.logo && !mods.ctrl
    } else {
        mods.ctrl && !mods.logo
    }
}

fn terminal_link_matches_cached(
    s: &mut ShellState,
    key: &str,
) -> Vec<crate::terminal_emulator::TerminalLinkMatch> {
    let Some(emulator) = s.terminal_emulators.get(key) else {
        return Vec::new();
    };
    let (rows, cols) = emulator.size();
    let output_seq = s.terminal_output_seqs.get(key).copied().unwrap_or(0);
    let output_rev = s.terminal_output_rev;
    if let Some((cached_seq, cached_rev, cached_rows, cached_cols, cached)) =
        s.terminal_link_cache.get(key)
    {
        if *cached_seq == output_seq
            && *cached_rev == output_rev
            && *cached_rows == rows
            && *cached_cols == cols
        {
            return cached.clone();
        }
    }
    let logical_rows = crate::terminal_emulator::terminal_logical_rows(emulator);
    let matches = crate::terminal_emulator::extract_terminal_logical_links(&logical_rows);
    if s.terminal_link_cache.len() >= 512 {
        s.terminal_link_cache.clear();
    }
    s.terminal_link_cache.insert(
        key.to_string(),
        (output_seq, output_rev, rows, cols, matches.clone()),
    );
    matches
}

fn terminal_link_activation_at_cached(
    s: &mut ShellState,
    key: &str,
    x: f32,
    y: f32,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Option<crate::terminal_emulator::TerminalLinkMatch> {
    if x < 10.0 || y < 8.0 {
        return None;
    }
    let row_base = terminal_viewport_top(s.terminal_emulators.get(key)?);
    let col = ((x - 10.0) / metrics.cell_width).floor() as usize;
    let visual_row = ((y - 8.0) / metrics.cell_height).floor() as usize;
    let row = row_base + visual_row;
    terminal_link_matches_cached(s, key)
        .into_iter()
        .find(|link| crate::terminal_emulator::terminal_link_hit(link, row, col))
}

fn terminal_link_hover_layers(
    s: &ShellState,
    storage_key: &str,
    metrics: crate::terminal_emulator::TerminalMetrics,
    underline_color: Color,
) -> Vec<El> {
    let Some(link) = s.terminal_link_hovers.get(storage_key) else {
        return Vec::new();
    };
    let Some(emulator) = s.terminal_emulators.get(storage_key) else {
        return Vec::new();
    };
    let (rows, cols) = emulator.size();
    let rows = rows as usize;
    let cols = cols as usize;
    let top = terminal_viewport_top(emulator);
    let bottom = top + rows;
    if link.end_row < top || link.start_row >= bottom {
        return Vec::new();
    }
    let first = link.start_row.max(top);
    let last = link.end_row.min(bottom.saturating_sub(1));
    let mut layers = Vec::new();
    for logical_row in first..=last {
        let start_col = if logical_row == link.start_row { link.start_col } else { 0 };
        let end_col = if logical_row == link.end_row { link.end_col } else { cols };
        if end_col <= start_col {
            continue;
        }
        let visual_row = logical_row.saturating_sub(top);
        layers.push(
            el().key(format!(
                "{storage_key}-link-hover-{}-{}-{logical_row}",
                link.start_row, link.start_col
            ))
            .pin(
                Some(10.0 + start_col as f32 * metrics.cell_width),
                Some(8.0 + (visual_row + 1) as f32 * metrics.cell_height - 2.0),
                None,
                None,
            )
            .w(((end_col - start_col) as f32 * metrics.cell_width).max(1.0))
            .h(1.0)
            .fill(underline_color),
        );
    }
    layers
}

fn terminal_mouse_cell(
    x: f32,
    y: f32,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> (u16, u16) {
    (
        ((x - 10.0).max(0.0) / metrics.cell_width).floor() as u16 + 1,
        ((y - 8.0).max(0.0) / metrics.cell_height).floor() as u16 + 1,
    )
}

fn terminal_mouse_wheel_data(
    x: f32,
    y: f32,
    dy: f32,
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
    metrics: crate::terminal_emulator::TerminalMetrics,
) -> Option<String> {
    let (col, row) = terminal_mouse_cell(x, y, metrics);
    // Positive Rune wheel deltas move content downward, which is the terminal's
    // wheel-up direction; xterm encodes wheel up as button 64 and down as 65.
    let button = if dy > 0.0 { 64u8 } else { 65u8 };
    crate::terminal_emulator::terminal_mouse_report(
        mode,
        encoding,
        crate::terminal_emulator::TerminalMousePhase::Press,
        button,
        col,
        row,
        0,
    )
}

fn dock_terminal(
    output: &str,
    k: &Kit,
    s: &ShellState,
    workspace: bool,
    thread_id: &str,
    terminal_id: &str,
) -> El {
    let input_key = if workspace { "workspace-terminal-input" } else { "terminal-input" };
    let shell_key = if workspace { "workspace-terminal" } else { "dock-terminal" };
    let lines_key = if workspace { "workspace-terminal-lines" } else { "dock-terminal-lines" };
    let palette = crate::terminal_emulator::terminal_palette(s.ui_dark_theme());
    let terminal_family_stack = crate::terminal_emulator::effective_terminal_family_stack(
        &s.terminal_font_family_input.text,
    );
    let terminal_font_size = crate::terminal_emulator::normalize_terminal_font_size(Some(
        s.terminal_font_size_px,
    )) as f32;
    let measured_font = rune::TextStyle::new(
        terminal_font_size,
        crate::terminal_emulator::TERMINAL_FONT_WEIGHT,
    )
    .family(rune::Family::SystemMono);
    let metrics = crate::terminal_emulator::measure_terminal_metrics(
        measured_font,
        Some(&terminal_family_stack),
    );
    let font = measured_font.lh(metrics.cell_height);
    let mut view = col().key(lines_key)
        .px(10.0)
        .py(8.0)
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .selection_group(true);
    let mut visible_cursor = None;
    let mut mouse_reporting = false;
    if let Some(emulator) = s.terminal_emulator_for(thread_id, terminal_id) {
        mouse_reporting = emulator.mouse_reporting();
        let rendered_rows = if emulator.scrollback_offset == 0 {
            visible_cursor = crate::terminal_emulator::visible_terminal_cursor(emulator.screen());
            let cursor_visible = !crate::terminal_emulator::terminal_cursor_blinks(emulator.screen())
                || s.terminal_cursor_blink_on;
            crate::terminal_emulator::render_terminal_rows_with_cursor_visibility(
                emulator.screen(),
                &palette,
                cursor_visible,
            )
        } else {
            let screen = emulator.screen_at_scrollback();
            crate::terminal_emulator::render_terminal_rows(&screen, &palette)
        };
        for (i, line) in rendered_rows.into_iter().enumerate() {
            let text_len = line.text.len();
            let line_view = text(line.text)
                .font(font)
                .color(palette.foreground)
                .spans(line.spans)
                .selectable(!mouse_reporting)
                .key(format!("{lines_key}-line-{i}"));
            let line_view = line_view.span_family(0..text_len, terminal_family_stack.clone());
            view = view.child(line_view);
        }
    } else if output.is_empty() {
        let placeholder = text("$ ".to_string()).font(font).color(k.c.text_muted);
        let placeholder = placeholder.span_family(0..2, terminal_family_stack.clone());
        view = view.child(placeholder);
    }

    let cursor_layer = visible_cursor
        .filter(|_| {
            s.terminal_emulator_for(thread_id, terminal_id)
                .map(|emulator| {
                    emulator.scrollback_offset == 0
                        && (!crate::terminal_emulator::terminal_cursor_blinks(emulator.screen())
                            || s.terminal_cursor_blink_on)
                })
                .unwrap_or(false)
        })
        .map(|(row, col, shape)| {
            let cell_x = 10.0 + col as f32 * metrics.cell_width;
            let cell_y = 8.0 + row as f32 * metrics.cell_height;
            match shape {
                crate::terminal_emulator::TerminalCursorShape::Bar => el()
                    .key(format!("{input_key}-cursor-bar"))
                    .pin(Some(cell_x), Some(cell_y), None, None)
                    .w(1.0)
                    .h(metrics.cell_height)
                    .fill(palette.cursor),
                crate::terminal_emulator::TerminalCursorShape::Underline => el()
                    .key(format!("{input_key}-cursor-underline"))
                    .pin(
                        Some(cell_x),
                        Some(cell_y + metrics.cell_height - 2.0),
                        None,
                        None,
                    )
                    .w(metrics.cell_width)
                    .h(2.0)
                    .fill(palette.cursor),
                crate::terminal_emulator::TerminalCursorShape::Block => el()
                    .key(format!("{input_key}-cursor-inline"))
                    .w(0.0)
                    .h(0.0),
            }
        })
        .unwrap_or_else(|| el().key(format!("{input_key}-cursor-none")).w(0.0).h(0.0));

    let storage_key = ShellState::terminal_storage_key(thread_id, terminal_id);
    let layout_key = storage_key.clone();
    let key_thread = thread_id.to_string();
    let key_terminal = terminal_id.to_string();
    let wheel_thread = thread_id.to_string();
    let wheel_terminal = terminal_id.to_string();
    let wheel_key = storage_key.clone();
    let paste_thread = thread_id.to_string();
    let paste_terminal = terminal_id.to_string();
    let paste_key = storage_key.clone();
    let search_input_key = format!("{input_key}-search-input");
    let search_open_key = storage_key.clone();
    let search_open_input_key = search_input_key.clone();
    let drag_key = storage_key.clone();
    let drag_thread = thread_id.to_string();
    let drag_terminal = terminal_id.to_string();
    let move_key = storage_key.clone();
    let move_thread = thread_id.to_string();
    let move_terminal = terminal_id.to_string();
    let press_key = storage_key.clone();
    let hover_key = storage_key.clone();
    let hover_clear_key = storage_key.clone();

    let mut terminal_el = el().key(input_key)
        .role("application")
        .label("Terminal")
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .focusable(true)
        .focus_on_press()
        .on_focus_change(move |s: &mut ShellState, focused, _tx| {
            if workspace {
                s.workspace_terminal_input.focused = focused;
            } else {
                s.terminal_input.focused = focused;
            }
        })
        .on_layout_tx(move |s: &mut ShellState, rect, _tx| {
            let width = (rect[2] - 20.0).max(0.0);
            let height = (rect[3] - 16.0).max(0.0);
            let fitted = s
                .terminal_emulator_mut(&layout_key)
                .note_layout(width, height, metrics);
            if let Some((cols, rows)) = fitted {
                schedule_terminal_backend_resize(s, &layout_key, cols, rows);
            }
        })
        .on_key(move |s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx| {
            let key = paste_key.clone();
            if ev.is_command('f') && !ev.mods.alt && !ev.mods.shift {
                open_terminal_search(s, &search_open_key, &search_open_input_key, tx);
                return true;
            }
            if (ev.is_command('v') || (ev.key == rune::Key::Insert && ev.mods.shift))
                && !ev.mods.alt
            {
                let thread = paste_thread.clone();
                let terminal = paste_terminal.clone();
                let key_for_mode = key.clone();
                tx.read_clipboard(move |s: &mut ShellState, content, _tx| {
                    let pasted = content.text();
                    if pasted.is_empty() {
                        return;
                    }
                    let bracketed = s
                        .terminal_emulators
                        .get(&key_for_mode)
                        .map(|emulator| emulator.bracketed_paste())
                        .unwrap_or(false);
                    send_terminal_target_data(
                        &thread,
                        &terminal,
                        crate::terminal_emulator::terminal_paste_data(pasted, bracketed),
                    );
                });
                return true;
            }
            if ev.mods.shift && (ev.key == rune::Key::PageUp || ev.key == rune::Key::PageDown) {
                let emulator = s.terminal_emulator_mut(&key);
                let (rows, _) = emulator.size();
                let amount = rows.saturating_sub(1).max(1) as isize;
                emulator.scroll_lines(if ev.key == rune::Key::PageUp { amount } else { -amount });
                return true;
            }
            let application_cursor = s
                .terminal_emulators
                .get(&key)
                .map(|emulator| emulator.application_cursor())
                .unwrap_or(false);
            if let Some(data) = crate::terminal_emulator::terminal_key_data(ev, application_cursor) {
                if let Some(emulator) = s.terminal_emulators.get_mut(&key) {
                    emulator.scrollback_offset = 0;
                }
                send_terminal_target_data(&key_thread, &key_terminal, data);
                return true;
            }
            false
        })
        .on_wheel(move |s: &mut ShellState, wheel, _tx| {
            let emulator = s.terminal_emulator_mut(&wheel_key);
            if emulator.mouse_reporting() {
                let mode = emulator.screen().mouse_protocol_mode();
                let encoding = emulator.screen().mouse_protocol_encoding();
                if let Some(data) = terminal_mouse_wheel_data(
                    wheel.x, wheel.y, wheel.dy, mode, encoding, metrics,
                ) {
                    send_terminal_target_data(&wheel_thread, &wheel_terminal, data);
                }
                return true;
            }
            let lines = if let Some(ticks) = wheel.ticks {
                (ticks.abs().ceil() as isize).max(1) * 3
            } else {
                (wheel.dy.abs() / metrics.cell_height).ceil() as isize
            };
            emulator.scroll_lines(if wheel.dy > 0.0 { lines } else { -lines });
            true
        })
        .on_pointer_move_local(move |s: &mut ShellState, point, tx| {
            if mouse_reporting || !terminal_link_activation_modifier(tx) {
                s.terminal_link_hovers.remove(&hover_key);
                return;
            }
            let next = terminal_link_activation_at_cached(
                s,
                &hover_key,
                point.x,
                point.y,
                metrics,
            );
            match next {
                Some(link) => {
                    s.terminal_link_hovers.insert(hover_key.clone(), link);
                }
                None => {
                    s.terminal_link_hovers.remove(&hover_key);
                }
            }
        })
        .on_hover_change(move |s: &mut ShellState, inside, _tx| {
            if !inside {
                s.terminal_link_hovers.remove(&hover_clear_key);
            }
        })
        .on_any_press(move |s: &mut ShellState, button, point, tx| {
            if button != rune::PointerButton::Primary || !terminal_link_activation_modifier(tx) {
                return;
            }
            let Some(link) = terminal_link_activation_at_cached(s, &press_key, point.x, point.y, metrics)
            else {
                return;
            };
            match link.kind {
                crate::terminal_emulator::TerminalLinkKind::Url => {
                    let _ = tx.open_url(&link.text);
                }
                crate::terminal_emulator::TerminalLinkKind::Path => {
                    let cwd = s
                        .terminal_cwds
                        .get(&press_key)
                        .cloned()
                        .unwrap_or_default();
                    let target = crate::terminal_emulator::resolve_terminal_path_link_target(
                        &link.text,
                        &cwd,
                    );
                    crate::commands::send(crate::commands::ShellCommand::OpenPathInEditor(target));
                }
            }
        });

    if s.terminal_link_hovers.contains_key(&storage_key) {
        terminal_el = terminal_el.cursor(rune::Cursor::Pointer);
    }

    if mouse_reporting {
        terminal_el = terminal_el
            .pointer_buttons([rune::PointerButton::Secondary, rune::PointerButton::Middle])
            .on_drag(move |s: &mut ShellState, drag, tx| {
                let Some((mode, encoding)) = s
                    .terminal_emulators
                    .get(&drag_key)
                    .map(|emulator| {
                        (
                            emulator.screen().mouse_protocol_mode(),
                            emulator.screen().mouse_protocol_encoding(),
                        )
                    })
                else {
                    return;
                };
                let phase = match drag.phase {
                    rune::Phase::Down => crate::terminal_emulator::TerminalMousePhase::Press,
                    rune::Phase::Move => crate::terminal_emulator::TerminalMousePhase::Motion,
                    rune::Phase::Up => crate::terminal_emulator::TerminalMousePhase::Release,
                };
                let button = match tx.button() {
                    rune::PointerButton::Primary => 0,
                    rune::PointerButton::Middle => 1,
                    rune::PointerButton::Secondary => 2,
                    _ => return,
                };
                let mods = tx.mods();
                let modifiers = crate::terminal_emulator::terminal_mouse_modifier_bits(
                    mods.ctrl,
                    mods.alt,
                    mods.shift,
                );
                let (col, row) = terminal_mouse_cell(drag.x, drag.y, metrics);
                if let Some(data) = crate::terminal_emulator::terminal_mouse_report(
                    mode, encoding, phase, button, col, row, modifiers,
                ) {
                    send_terminal_target_data(&drag_thread, &drag_terminal, data);
                }
            })
            .on_pointer_move_local(move |s: &mut ShellState, pointer, tx| {
                if tx.pressing() {
                    return;
                }
                let Some((mode, encoding)) = s
                    .terminal_emulators
                    .get(&move_key)
                    .map(|emulator| {
                        (
                            emulator.screen().mouse_protocol_mode(),
                            emulator.screen().mouse_protocol_encoding(),
                        )
                    })
                else {
                    return;
                };
                if mode != vt100::MouseProtocolMode::AnyMotion {
                    return;
                }
                let (col, row) = terminal_mouse_cell(pointer.x, pointer.y, metrics);
                let mods = tx.mods();
                let modifiers = crate::terminal_emulator::terminal_mouse_modifier_bits(
                    mods.ctrl,
                    mods.alt,
                    mods.shift,
                );
                if let Some(data) = crate::terminal_emulator::terminal_mouse_report(
                    mode,
                    encoding,
                    crate::terminal_emulator::TerminalMousePhase::Motion,
                    3,
                    col,
                    row,
                    modifiers,
                ) {
                    send_terminal_target_data(&move_thread, &move_terminal, data);
                }
            });
    }

    let search_highlights = terminal_search_highlight_layers(s, &storage_key, metrics);
    let link_hovers = terminal_link_hover_layers(s, &storage_key, metrics, palette.foreground);
    let mut terminal_shell = col().key(shell_key)
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .fill(palette.background);
    for highlight in search_highlights {
        terminal_shell = terminal_shell.child(highlight);
    }
    terminal_shell = terminal_shell.child(view);
    for hover in link_hovers {
        terminal_shell = terminal_shell.child(hover);
    }
    terminal_shell = terminal_shell
        .child(cursor_layer)
        .child(terminal_search_overlay(k, s, input_key, &storage_key));

    terminal_el.child(terminal_shell).into()
}

#[cfg(test)]
mod terminal_search_tests {
    use super::*;

    fn searched_state(content: &str) -> (ShellState, String) {
        let mut s = ShellState::default();
        let key = ShellState::terminal_storage_key("thread", "default");
        let emulator = s.terminal_emulator_mut(&key);
        emulator.process(content);
        s.terminal_output_rev = 1;
        let search = s.terminal_searches.entry(key.clone()).or_default();
        search.open = true;
        search.input.amend_text("hello");
        (s, key)
    }

    #[test]
    fn refresh_collects_matches_and_close_clears_query() {
        let (mut s, key) = searched_state("hello one\r\nhello two\r\n");
        assert!(refresh_terminal_search(&mut s, &key, false));
        let search = s.terminal_searches.get(&key).unwrap();
        assert_eq!(search.matches.len(), 2);
        assert_eq!(search.active_match, Some(0));
        close_terminal_search(&mut s, &key);
        let search = s.terminal_searches.get(&key).unwrap();
        assert!(!search.open);
        assert!(search.input.text.is_empty());
        assert!(search.matches.is_empty());
    }

    #[test]
    fn activate_next_previous_wraps_and_reveals_scrollback_match() {
        let mut s = ShellState::default();
        let key = ShellState::terminal_storage_key("thread", "default");
        s.terminal_emulators.insert(
            key.clone(),
            crate::terminal_emulator::TerminalEmulator::new(3, 12),
        );
        {
            let emulator = s.terminal_emulator_mut(&key);
            emulator.process("hello top\r\nfill one\r\nfill two\r\nhello end\r\n");
        }
        s.terminal_output_rev = 1;
        {
            let search = s.terminal_searches.entry(key.clone()).or_default();
            search.open = true;
            search.input.amend_text("hello");
        }
        assert!(refresh_terminal_search(&mut s, &key, false));
        assert_eq!(
            s.terminal_searches.get(&key).unwrap().matches.len(),
            2,
        );
        s.terminal_searches.get_mut(&key).unwrap().active_match = Some(0);
        terminal_search_activate(&mut s, &key, true);
        assert_eq!(s.terminal_searches.get(&key).unwrap().active_match, Some(1));
        terminal_search_activate(&mut s, &key, true);
        assert_eq!(s.terminal_searches.get(&key).unwrap().active_match, Some(0));
        assert!(s.terminal_emulators.get(&key).unwrap().scrollback_offset > 0);
        terminal_search_activate(&mut s, &key, false);
        assert_eq!(s.terminal_searches.get(&key).unwrap().active_match, Some(1));
    }

    #[test]
    fn ctrl_click_position_finds_terminal_link() {
        let mut s = ShellState::default();
        let key = ShellState::terminal_storage_key("thread", "default");
        s.terminal_emulator_mut(&key).process("open https://example.com/docs
");
        let metrics = crate::terminal_emulator::TerminalMetrics::default();
        let x = 10.0 + 6.5 * metrics.cell_width;
        let y = 8.0 + 0.5 * metrics.cell_height;
        let link = terminal_link_activation_at(&s, &key, x, y, metrics).unwrap();
        assert_eq!(link.kind, crate::terminal_emulator::TerminalLinkKind::Url);
        assert_eq!(link.text, "https://example.com/docs");
        assert!(terminal_link_activation_at(&s, &key, 10.0, y, metrics).is_none());
    }

    #[test]
    fn case_toggle_requires_matching_case() {
        let (mut s, key) = searched_state("HELLO upper\r\nhello lower\r\n");
        assert!(refresh_terminal_search(&mut s, &key, false));
        assert_eq!(s.terminal_searches.get(&key).unwrap().matches.len(), 2);
        s.terminal_searches.get_mut(&key).unwrap().case_sensitive = true;
        s.terminal_output_rev = 2;
        assert!(refresh_terminal_search(&mut s, &key, false));
        assert_eq!(s.terminal_searches.get(&key).unwrap().matches.len(), 1);
    }
}

fn terminal_workspace_overlay(s: &ShellState, k: &Kit) -> El {
    let (thread_id, terminal_id) = s.workspace_terminal_key();
    let output = s.terminal_output_for(&thread_id, &terminal_id);
    col().key("terminal-workspace-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c("#0d0d0d"))
        .child(dock_terminal(output, k, s, true, &thread_id, &terminal_id))
        .into()
}

fn dock_pane_label(kind: &str) -> &'static str {
    match kind {
        "canvas" => "Synara Design",
        "terminal" => "Terminal",
        "browser" => "Browser",
        "mods" => "Mods",
        "explorer" => "Files",
        "sidechat" => "Side chats",
        "device" => "iOS Simulator",
        _ => "Panel",
    }
}

fn open_latest_sidechat_for_thread(s: &mut ShellState) {
    let Some(selected) = s.selected_thread.clone() else {
        return;
    };
    if !s.sidechat_thread_id.is_empty()
        && s.threads.iter().any(|t| {
            t.id == s.sidechat_thread_id
                && t.sidechat_source_thread_id == selected
                && t.sidechat_expired_at.is_empty()
        })
    {
        return;
    }
    let next = s
        .threads
        .iter()
        .rev()
        .find(|t| t.sidechat_source_thread_id == selected && t.sidechat_expired_at.is_empty())
        .map(|t| t.id.clone());
    if let Some(tid) = next {
        s.sidechat_thread_id = tid.clone();
        crate::commands::send(crate::commands::ShellCommand::OpenSidechat(tid));
    } else if !s.sidechat_creating {
        crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
    }
}

fn selected_terminal_workspace(s: &ShellState) -> state::TerminalWorkspaceState {
    let thread_id = s.terminal_thread_key();
    s.terminal_workspace_for(&thread_id)
}

fn terminal_cursor_visible_surface(s: &ShellState) -> bool {
    s.window_focused
        && (terminal_workspace_terminal_tab_active(s)
            || (s.terminal_active && s.dock_active == "terminal"))
}

fn start_terminal_font_metric_watch(handle: rune::AppHandle<ShellState>) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            // Installed families named only by a terminal span can finish loading
            // after the first grid measurement. `font_epoch` does not cover every
            // asynchronous system-font arrival, so remeasure periodically; the
            // update is cheap and redraws only when the measured metrics changed.
            handle.update_if(|s, _tx| apply_terminal_font_metrics(s));
        }
    });
}

fn start_terminal_cursor_blink(handle: rune::AppHandle<ShellState>) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(530));
            let handle = handle.clone();
            handle.update_if(|s, _tx| {
                if !terminal_cursor_visible_surface(s) {
                    let restore = !s.terminal_cursor_blink_on;
                    s.terminal_cursor_blink_on = true;
                    return restore;
                }
                s.terminal_cursor_blink_on = !s.terminal_cursor_blink_on;
                true
            });
        }
    });
}

fn terminal_workspace_open(s: &ShellState) -> bool {
    selected_terminal_workspace(s).terminal_open
}

fn terminal_workspace_terminal_tab_active(s: &ShellState) -> bool {
    let workspace = selected_terminal_workspace(s);
    workspace.terminal_open
        && (workspace.workspace_layout == "terminal-only" || workspace.workspace_active_tab == "terminal")
}

fn terminal_workspace_chat_tab_active(s: &ShellState) -> bool {
    let workspace = selected_terminal_workspace(s);
    workspace.terminal_open && workspace.workspace_layout == "both" && workspace.workspace_active_tab == "chat"
}

fn open_thread_chat_page_state(workspace: &mut state::TerminalWorkspaceState) {
    let open_in_workspace = workspace.terminal_open;
    workspace.entry_point = "chat".into();
    if open_in_workspace {
        workspace.workspace_layout = "both".into();
        workspace.workspace_active_tab = "chat".into();
    }
    normalize_terminal_workspace_state(workspace);
}

fn open_thread_terminal_page_state(
    workspace: &mut state::TerminalWorkspaceState,
    terminal_only: Option<bool>,
) {
    let terminal_only = terminal_only.unwrap_or_else(|| {
        if workspace.entry_point == "terminal" {
            workspace.workspace_layout == "terminal-only"
        } else {
            true
        }
    });
    workspace.entry_point = "terminal".into();
    workspace.terminal_open = true;
    workspace.has_session = true;
    if terminal_only {
        workspace.workspace_layout = "terminal-only".into();
    }
    workspace.workspace_active_tab = "terminal".into();
    normalize_terminal_workspace_state(workspace);
}

fn close_workspace_chat_state(workspace: &mut state::TerminalWorkspaceState) {
    if workspace.workspace_layout == "terminal-only" {
        return;
    }
    workspace.workspace_layout = "terminal-only".into();
    workspace.workspace_active_tab = "terminal".into();
}

fn open_terminal_workspace(s: &mut ShellState, terminal_only: bool) {
    let thread_id = s.terminal_thread_key();
    {
        let workspace = s.terminal_workspace_mut(&thread_id);
        workspace.terminal_open = true;
        workspace.has_session = true;
        if terminal_only {
            workspace.workspace_layout = "terminal-only".into();
        }
        workspace.workspace_active_tab = "terminal".into();
        normalize_terminal_workspace_state(workspace);
    }
    persist_terminal_workspaces(s);
    crate::commands::send(crate::commands::ShellCommand::TerminalOpen(true));
}

fn toggle_terminal_workspace(s: &mut ShellState) {
    if terminal_workspace_terminal_tab_active(s) {
        let thread_id = s.terminal_thread_key();
        s.terminal_workspace_mut(&thread_id).terminal_open = false;
        persist_terminal_workspaces(s);
        return;
    }
    open_terminal_workspace(s, false);
}

fn set_terminal_workspace_tab(s: &mut ShellState, tab: &str) {
    if !terminal_workspace_open(s) {
        return;
    }
    let thread_id = s.terminal_thread_key();
    let workspace = s.terminal_workspace_mut(&thread_id);
    if tab == "chat" {
        workspace.workspace_layout = "both".into();
        workspace.workspace_active_tab = "chat".into();
    } else {
        workspace.workspace_active_tab = "terminal".into();
    }
    normalize_terminal_workspace_state(workspace);
    persist_terminal_workspaces(s);
}

pub(crate) fn close_terminal_in_workspace_state(
    workspace: &mut state::TerminalWorkspaceState,
    terminal_id: &str,
) {
    if !workspace.terminal_ids.iter().any(|id| id == terminal_id) {
        return;
    }
    if workspace.terminal_ids.len() > 1 {
        workspace.terminal_ids.retain(|id| id != terminal_id);
        workspace.terminal_labels_by_id.remove(terminal_id);
        if workspace.active_terminal_id == terminal_id {
            workspace.active_terminal_id = workspace
                .terminal_ids
                .first()
                .cloned()
                .unwrap_or_else(|| "default".into());
        }
        return;
    }

    // Late close/output events still belong to the retired PTY, including across
    // renderer reconnects; upstream therefore replaces the final id instead of reusing it.
    let replacement = format!("terminal-{}", uuid::Uuid::new_v4());
    let entry_point = workspace.entry_point.clone();
    let layout = workspace.workspace_layout.clone();
    *workspace = state::TerminalWorkspaceState {
        entry_point,
        terminal_open: false,
        has_session: false,
        workspace_layout: layout,
        workspace_active_tab: "terminal".into(),
        terminal_ids: vec![replacement.clone()],
        terminal_labels_by_id: std::collections::HashMap::from([(
            replacement.clone(),
            "Terminal 1".into(),
        )]),
        active_terminal_id: replacement,
    };
}

fn terminal_close_confirmation_enabled(s: &ShellState) -> bool {
    s.settings_toggles
        .get("chats-confirm-terminal")
        .copied()
        .unwrap_or(true)
}

fn terminal_key_has_running_activity(s: &ShellState, thread_id: &str, terminal_id: &str) -> bool {
    let key = state::ShellState::terminal_storage_key(thread_id, terminal_id);
    s.terminal_activity_running.contains(&key)
}

fn should_prompt_for_terminal_close(s: &ShellState, thread_id: &str, terminal_id: &str) -> bool {
    terminal_close_confirmation_enabled(s)
        && terminal_key_has_running_activity(s, thread_id, terminal_id)
}

fn request_close_active_terminal(s: &mut ShellState) {
    let (thread_id, terminal_id) = s.workspace_terminal_key();
    if should_prompt_for_terminal_close(s, &thread_id, &terminal_id) {
        s.terminal_close_confirm = Some((thread_id, terminal_id));
        return;
    }
    crate::commands::send(crate::commands::ShellCommand::TerminalClose(true));
}

fn close_terminal_workspace_view(s: &mut ShellState) {
    if !terminal_workspace_open(s) {
        return;
    }
    if terminal_workspace_chat_tab_active(s) {
        let thread_id = s.terminal_thread_key();
        {
            let workspace = s.terminal_workspace_mut(&thread_id);
            if workspace.entry_point == "chat" {
                workspace.terminal_open = false;
            } else {
                close_workspace_chat_state(workspace);
            }
        }
        persist_terminal_workspaces(s);
        return;
    }
    request_close_active_terminal(s);
}

#[cfg(test)]
mod sidebar_palette_tests {
    use super::*;

    fn palette_fixture() -> state::ShellState {
        let mut s = state::ShellState::default();
        s.projects = vec![state::ProjectRow {
            id: "project-1".into(),
            name: "Notification Workspace".into(),
            root: r"C:\work\notification-workspace".into(),
            ..Default::default()
        }];
        s.threads = vec![
            state::ThreadRow {
                id: "old".into(),
                title: "Old chat".into(),
                project_id: "project-1".into(),
                preview: "nothing relevant".into(),
                provider: "codex".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                updated_at: "2026-01-01T00:00:00Z".into(),
                ..Default::default()
            },
            state::ThreadRow {
                id: "new".into(),
                title: "refund".into(),
                project_id: "project-1".into(),
                preview: "deploy finished".into(),
                provider: "claude".into(),
                created_at: "2026-01-02T00:00:00Z".into(),
                updated_at: "2026-01-02T00:00:00Z".into(),
                ..Default::default()
            },
        ];
        s
    }

    #[test]
    fn empty_palette_shows_recent_threads_before_actions() {
        let s = palette_fixture();
        let rows = sidebar_palette_rows(&s);
        assert_eq!(rows[0].group, "Recent chats");
        assert_eq!(rows[0].target, SidebarPaletteTarget::Thread("new".into()));
        assert!(rows.iter().any(|row| row.group == "Quick actions"));
        assert!(rows.iter().any(|row| row.group == "Settings"));
        assert!(!rows.iter().any(|row| row.group == "Projects"));
    }

    #[test]
    fn title_matches_outrank_message_and_project_matches() {
        let mut s = palette_fixture();
        s.sidebar_palette_input = rune::TextEdit::new("refund");
        s.sidebar_palette_server_matches.insert(
            "old".into(),
            ("refund webhook failed".into(), 2),
        );
        let rows = sidebar_palette_rows(&s);
        assert_eq!(rows[0].target, SidebarPaletteTarget::Thread("new".into()));
        assert!(rows.iter().any(|row| row.target == SidebarPaletteTarget::Thread("old".into())));
    }

    #[test]
    fn windows_path_query_switches_palette_to_folder_rows() {
        let mut s = palette_fixture();
        s.sidebar_palette_open = true;
        s.sidebar_palette_input = rune::TextEdit::new(r"C:\Users\");
        s.sidebar_palette_browse_entries = vec![
            ("Administrator".into(), r"C:\Users\Administrator".into()),
            ("Public".into(), r"C:\Users\Public".into()),
        ];
        let rows = sidebar_palette_rows(&s);
        assert_eq!(rows[0].target, SidebarPaletteTarget::BrowseUp);
        assert_eq!(rows[1].target, SidebarPaletteTarget::Folder(r"C:\Users\Administrator".into()));
        assert!(rows.iter().all(|row| row.group == "Folders"));
    }

    #[test]
    fn folder_activation_navigates_without_closing_palette() {
        let mut s = palette_fixture();
        s.sidebar_palette_open = true;
        s.sidebar_palette_input = rune::TextEdit::new(r"C:\Users\");
        activate_sidebar_palette_target(
            &mut s,
            SidebarPaletteTarget::Folder(r"C:\Users\Administrator".into()),
        );
        assert!(s.sidebar_palette_open);
        assert_eq!(s.sidebar_palette_input.text, r"C:\Users\Administrator\");
    }

    #[test]
    fn project_and_action_matches_use_upstream_groups() {
        let mut s = palette_fixture();
        s.sidebar_palette_input = rune::TextEdit::new("notification");
        let rows = sidebar_palette_rows(&s);
        assert!(rows.iter().any(|row| row.group == "Projects" && row.target == SidebarPaletteTarget::Project("project-1".into())));

        s.sidebar_palette_input = rune::TextEdit::new("usage");
        let rows = sidebar_palette_rows(&s);
        assert!(rows.iter().any(|row| row.group == "Actions" && row.target == SidebarPaletteTarget::Action("usage-settings")));
    }

    #[test]
    fn action_keywords_use_upstream_scoring() {
        let mut s = palette_fixture();
        s.sidebar_palette_input = rune::TextEdit::new("home");
        let rows = sidebar_palette_rows(&s);
        assert!(rows.iter().any(|row| row.target == SidebarPaletteTarget::Action("new-chat")));

        s.sidebar_palette_input = rune::TextEdit::new("repo");
        let rows = sidebar_palette_rows(&s);
        assert!(rows.iter().any(|row| row.target == SidebarPaletteTarget::Action("add-project")));

        s.sidebar_palette_input = rune::TextEdit::new("provider quota");
        let rows = sidebar_palette_rows(&s);
        assert!(rows.iter().any(|row| row.target == SidebarPaletteTarget::Action("usage-settings")));
    }

    #[test]
    fn empty_actions_show_dynamic_shortcuts_instead_of_descriptions() {
        let mut s = palette_fixture();
        s.keybindings_loaded = true;
        s.keybindings = vec![
            serde_json::json!({"command":"chat.newChat","shortcut":{"key":"n","modKey":true,"altKey":true}}),
            serde_json::json!({"command":"chat.new","shortcut":{"key":"n","modKey":true}}),
            serde_json::json!({"command":"sidebar.addProject","shortcut":{"key":"o","modKey":true,"shiftKey":true}}),
            serde_json::json!({"command":"settings.usage","shortcut":{"key":"u","modKey":true,"shiftKey":true}}),
        ];
        let rows = sidebar_palette_rows(&s);
        let action_row = |id: &str| {
            rows.iter()
                .find(|row| matches!(&row.target, SidebarPaletteTarget::Action(action) if *action == id))
                .unwrap_or_else(|| panic!("missing palette action {id}"))
        };
        let new_chat_shortcut = if cfg!(target_os = "macos") { "\u{2325}\u{2318}N" } else { "Ctrl+Alt+N" };
        let new_thread_shortcut = if cfg!(target_os = "macos") { "\u{2318}N" } else { "Ctrl+N" };
        let add_project_shortcut = if cfg!(target_os = "macos") { "\u{21e7}\u{2318}O" } else { "Ctrl+Shift+O" };
        let usage_shortcut = if cfg!(target_os = "macos") { "\u{21e7}\u{2318}U" } else { "Ctrl+Shift+U" };
        assert_eq!(action_row("new-chat").meta, new_chat_shortcut);
        assert_eq!(action_row("new-thread").meta, new_thread_shortcut);
        assert_eq!(action_row("add-project").meta, add_project_shortcut);
        assert_eq!(action_row("usage-settings").meta, usage_shortcut);
        assert_eq!(action_row("settings").meta, "");
        assert!(rows
            .iter()
            .filter(|row| matches!(row.target, SidebarPaletteTarget::Action(_)))
            .all(|row| !row.meta.ends_with('.')));
    }

    #[test]
    fn new_chat_action_and_keybinding_open_empty_landing() {
        let mut s = palette_fixture();
        s.surface = "settings".into();
        s.selected_thread = Some("new".into());
        s.messages.push(state::MessageRow {
            role: "assistant".into(),
            body: "existing transcript".into(),
            created_at: "2026-01-02T00:00:00Z".into(),
        });
        activate_sidebar_palette_target(&mut s, SidebarPaletteTarget::Action("new-chat"));
        assert_eq!(s.surface, "chat");
        assert_eq!(s.selected_thread, None);
        assert!(s.messages.is_empty());

        let mut key_state = palette_fixture();
        key_state.surface = "settings".into();
        key_state.selected_thread = Some("new".into());
        key_state.messages.push(state::MessageRow {
            role: "assistant".into(),
            body: "existing transcript".into(),
            created_at: "2026-01-02T00:00:00Z".into(),
        });
        let mut rt = rune::Runtime::new(key_state, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.update(|s, tx| {
            assert!(dispatch_keybinding_command(s, "chat.newChat", tx));
        });
        assert_eq!(rt.state.surface, "chat");
        assert_eq!(rt.state.selected_thread, None);
        assert!(rt.state.messages.is_empty());
    }

    #[test]
    fn settings_entries_join_palette_only_for_non_empty_queries() {
        let s = palette_fixture();
        let rows = sidebar_palette_rows(&s);
        assert!(!rows.iter().any(|row| matches!(row.target, SidebarPaletteTarget::Settings(_))));

        let mut s = palette_fixture();
        s.sidebar_palette_input = rune::TextEdit::new("keybindings json");
        let rows = sidebar_palette_rows(&s);
        let row = rows
            .iter()
            .find(|row| {
                matches!(row.target, SidebarPaletteTarget::Settings(entry) if entry.title == "Keybindings")
            })
            .expect("keybindings settings row");
        assert_eq!(row.group, "Settings");
        assert_eq!(row.meta, "Keyboard shortcuts");
    }

    #[test]
    fn settings_palette_activation_opens_matching_section() {
        let mut s = palette_fixture();
        s.sidebar_palette_open = true;
        let entry = settings_search_entries()
            .iter()
            .find(|entry| entry.title == "Keybindings")
            .expect("keybindings entry");

        activate_sidebar_palette_target(&mut s, SidebarPaletteTarget::Settings(entry));

        assert!(!s.sidebar_palette_open);
        assert_eq!(s.surface, "settings");
        assert_eq!(s.settings_section, "shortcuts");
    }

    #[test]
    fn theme_command_queries_match_upstream_tokens() {
        assert!(palette_theme_command_modes("", true).is_empty());
        assert_eq!(palette_theme_command_modes("system", true), vec!["system"]);
        assert_eq!(palette_theme_command_modes("auto os", true), vec!["system"]);
        assert_eq!(palette_theme_command_modes("light", true), vec!["light", "system"]);
        assert_eq!(palette_theme_command_modes("dark", false), vec!["dark", "system"]);
        assert_eq!(palette_theme_command_modes("th", true), vec!["light", "system"]);
        assert_eq!(palette_theme_command_modes("appe", false), vec!["dark", "system"]);
        assert!(palette_theme_command_modes("themes", true).is_empty());
    }

    #[test]
    fn theme_commands_join_palette_configure_group() {
        let mut s = palette_fixture();
        s.dark_theme = true;
        s.theme_mode = "dark".into();
        s.sidebar_palette_input = rune::TextEdit::new("theme");
        let rows = sidebar_palette_rows(&s);
        let configure: Vec<_> = rows
            .iter()
            .filter(|row| row.group == "Configure")
            .map(|row| (row.target.clone(), row.title.clone()))
            .collect();
        assert_eq!(
            configure,
            vec![
                (SidebarPaletteTarget::ThemeMode("light"), "Switch to light theme".to_string()),
                (SidebarPaletteTarget::ThemeMode("system"), "Switch to system theme".to_string()),
            ],
        );
    }

    #[test]
    fn theme_command_activation_respects_active_mode_and_updates_inactive_mode() {
        let mut s = palette_fixture();
        s.sidebar_palette_open = true;
        s.theme_mode = "dark".into();
        s.dark_theme = true;

        activate_sidebar_palette_target_inner(
            &mut s,
            SidebarPaletteTarget::ThemeMode("dark"),
            false,
        );
        assert!(s.sidebar_palette_open);
        assert_eq!(s.theme_mode, "dark");
        assert!(s.dark_theme);

        activate_sidebar_palette_target_inner(
            &mut s,
            SidebarPaletteTarget::ThemeMode("light"),
            false,
        );
        assert!(!s.sidebar_palette_open);
        assert_eq!(s.theme_mode, "light");
        assert!(!s.dark_theme);
    }
}

#[cfg(test)]
mod feedback_tests {
    use super::*;

    #[test]
    fn feedback_action_is_a_settings_palette_action() {
        let s = crate::state::ShellState::default();
        let rows = sidebar_palette_rows(&s);
        let settings_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.group == "Settings")
            .map(|row| row.title.clone())
            .collect();
        assert_eq!(settings_rows, vec!["Feedback Synara", "Settings", "Usage settings"]);

        let mut s = crate::state::ShellState::default();
        s.sidebar_palette_input = rune::TextEdit::new("report issue");
        let rows = sidebar_palette_rows(&s);
        let feedback = rows
            .iter()
            .find(|row| matches!(&row.target, SidebarPaletteTarget::Action(action) if *action == "feedback"))
            .expect("feedback action row");
        assert_eq!(feedback.title, "Feedback Synara");
    }

    #[test]
    fn feedback_activation_opens_a_fresh_dialog() {
        let mut s = crate::state::ShellState::default();
        s.sidebar_palette_open = true;
        s.feedback_category = Some("bug".into());
        s.feedback_input = rune::TextEdit::new("old details");
        activate_sidebar_palette_target_inner(&mut s, SidebarPaletteTarget::Action("feedback"), false);
        assert!(!s.sidebar_palette_open);
        assert!(s.feedback_open);
        assert_eq!(s.feedback_category, None);
        assert!(s.feedback_input.text.is_empty());
        assert!(s.feedback_focus_pending);
    }

    #[test]
    fn feedback_details_are_capped_at_upstream_limit() {
        let mut s = crate::state::ShellState::default();
        s.feedback_input = rune::TextEdit::new(&"x".repeat(5_010));
        cap_feedback_details(&mut s);
        assert_eq!(s.feedback_input.text.encode_utf16().count(), 5_000);

        s.feedback_input = rune::TextEdit::new(&"🙂".repeat(2_501));
        cap_feedback_details(&mut s);
        assert_eq!(s.feedback_input.text.chars().count(), 2_500);
        assert_eq!(s.feedback_input.text.encode_utf16().count(), 5_000);
    }

    #[test]
    fn feedback_submission_uses_upstream_shape_and_privacy_safe_diagnostics() {
        let mut s = crate::state::ShellState::default();
        s.selected_thread = Some("thread-private-id".into());
        s.projects.push(state::ProjectRow {
            id: "project-private".into(),
            name: "Secret project".into(),
            root: "C:/secret/path".into(),
            kind: "project".into(),
            ..Default::default()
        });
        s.threads.push(state::ThreadRow {
            id: "thread-private-id".into(),
            title: "Secret thread".into(),
            project_id: "project-private".into(),
            provider: "codex".into(),
            turn_status: "error".into(),
            has_pending_approval: true,
            has_thread_error: true,
            model_selection: serde_json::json!({"provider":"codex","model":"gpt-test","runtimeMode":"full-access"}),
            ..Default::default()
        });
        s.messages.push(state::MessageRow {
            role: "user".into(),
            body: "secret prompt".into(),
            created_at: "now".into(),
        });
        s.feedback_category = Some("session".into());
        s.feedback_input = rune::TextEdit::new("  The session disconnected twice.  ");

        let submission = build_feedback_submission(&s).expect("valid submission");
        assert_eq!(submission["category"], "session");
        assert_eq!(submission["details"], "The session disconnected twice.");
        assert!(submission["summary"].as_str().unwrap().contains("I hit a session problem"));
        assert!(submission["summary"].as_str().unwrap().contains("Provider: codex"));
        assert!(submission["summary"].as_str().unwrap().contains("the thread was in an error state"));
        assert_eq!(submission["diagnostics"]["messageCount"], 1);
        assert_eq!(submission["diagnostics"]["hasPendingApproval"], true);
        assert_eq!(submission["diagnostics"]["hasThreadError"], true);

        let serialized = submission.to_string();
        assert!(!serialized.contains("Secret project"));
        assert!(!serialized.contains("Secret thread"));
        assert!(!serialized.contains("C:/secret/path"));
        assert!(!serialized.contains("secret prompt"));
        assert!(!serialized.contains("thread-private-id"));
        assert!(!serialized.contains("project-private"));
    }

    #[test]
    fn feedback_dialog_renders_categories_details_and_submit() {
        let mut s = crate::state::ShellState::default();
        open_feedback_dialog(&mut s);
        s.feedback_input = rune::TextEdit::new("A useful detail");
        s.tour_step = -1;
        s.onboarding_step = -1;
        let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented("feedback-overlay").is_some());
        assert!(rt.presented("feedback-card").is_some());
        assert!(rt.presented("feedback-category-bug").is_some());
        assert!(rt.presented("feedback-category-other").is_some());
        assert!(rt.presented("feedback-details-input").is_some());
        assert!(rt.presented("feedback-submit").is_some());
        assert!(rt.state.window_viewport_size[0] > 0.0);
        assert!(rt.state.window_viewport_size[1] > 0.0);
    }

    #[test]
    fn pointer_category_toggle_returns_focus_to_details() {
        let mut s = crate::state::ShellState::default();
        s.tour_step = -1;
        s.onboarding_step = -1;
        open_feedback_dialog(&mut s);
        let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.state.feedback_input.focused);
        let (x, y) = rt.find("feedback-category-bug").expect("bug category position");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.032);
        assert_eq!(rt.state.feedback_category.as_deref(), Some("bug"));
        assert!(rt.state.feedback_input.focused);
    }

    #[test]
    fn feedback_click_outside_dismisses_unless_sending() {
        let mut s = crate::state::ShellState::default();
        s.tour_step = -1;
        s.onboarding_step = -1;
        open_feedback_dialog(&mut s);
        let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        rt.pointer_down(4.0, 4.0);
        rt.pointer_up(4.0, 4.0);
        rt.frame(0.032);
        assert!(!rt.state.feedback_open);

        open_feedback_dialog(&mut rt.state);
        rt.state.feedback_sending = true;
        rt.frame(0.048);
        rt.pointer_down(4.0, 4.0);
        rt.pointer_up(4.0, 4.0);
        rt.frame(0.064);
        assert!(rt.state.feedback_open);
    }

    #[test]
    fn sending_feedback_hides_close_and_renders_spinner_content() {
        let mut s = crate::state::ShellState::default();
        s.tour_step = -1;
        s.onboarding_step = -1;
        open_feedback_dialog(&mut s);
        s.feedback_input = rune::TextEdit::new("A useful detail");
        s.feedback_sending = true;
        let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.presented("feedback-close").is_none());
        assert!(rt.presented("feedback-submit-content").is_some());
        assert!(rt.presented("feedback-submit").is_some());
    }

    #[test]
    fn empty_feedback_details_do_not_submit() {
        let mut s = crate::state::ShellState::default();
        s.feedback_input = rune::TextEdit::new("   ");
        assert!(build_feedback_submission(&s).is_none());
        submit_feedback_dialog(&mut s);
        assert!(!s.feedback_sending);
    }
}

#[cfg(test)]
mod plugin_library_cache_tests {
    use super::*;

    fn cache_entry(last_used_ms: u64) -> state::PluginLibraryCacheEntry {
        state::PluginLibraryCacheEntry {
            fetched_ms: last_used_ms,
            last_used_ms,
            ..Default::default()
        }
    }

    #[test]
    fn discovery_cache_gc_removes_only_unused_expired_entries() {
        let now_ms = 1_000_000;
        let gc_ms = state::PLUGIN_DISCOVERY_GC_TIME_MS;
        let mut cache = std::collections::HashMap::from([
            ("expired".to_string(), cache_entry(now_ms - gc_ms)),
            ("fresh".to_string(), cache_entry(now_ms - gc_ms + 1)),
            ("active".to_string(), cache_entry(now_ms - gc_ms - 60_000)),
        ]);

        let removed = state::collect_plugin_library_cache_garbage(
            &mut cache,
            Some("active"),
            now_ms,
        );

        assert_eq!(removed, 1);
        assert!(!cache.contains_key("expired"));
        assert!(cache.contains_key("fresh"));
        assert!(cache.contains_key("active"));
    }

    #[test]
    fn discovery_cache_gc_uses_last_use_not_fetch_time() {
        let now_ms = 1_000_000;
        let gc_ms = state::PLUGIN_DISCOVERY_GC_TIME_MS;
        let mut reused = cache_entry(now_ms - gc_ms - 60_000);
        reused.last_used_ms = now_ms - 1_000;
        let mut cache = std::collections::HashMap::from([
            ("reused".to_string(), reused),
            ("idle".to_string(), cache_entry(now_ms - gc_ms)),
        ]);

        let removed = state::collect_plugin_library_cache_garbage(&mut cache, None, now_ms);

        assert_eq!(removed, 1);
        assert!(cache.contains_key("reused"));
        assert!(!cache.contains_key("idle"));
    }
}

#[cfg(test)]
mod settings_search_tests {
    use super::*;

    #[test]
    fn settings_search_empty_query_returns_no_results() {
        assert!(ranked_settings_search_entries("").is_empty());
        assert!(ranked_settings_search_entries("   ").is_empty());
    }

    #[test]
    fn settings_search_ranks_exact_titles_before_section_matches() {
        let rows = ranked_settings_search_entries("desktop notifications");
        assert_eq!(rows.first().map(|entry| entry.title), Some("Desktop notifications"));
        assert!(rows.len() <= 12);
    }

    #[test]
    fn settings_search_uses_keywords_and_descriptions() {
        let rows = ranked_settings_search_entries("caffeinate");
        assert_eq!(rows.first().map(|entry| entry.title), Some("Keep computer awake"));
        let rows = ranked_settings_search_entries("pull request attribution");
        assert_eq!(rows.first().map(|entry| entry.title), Some("Add Synara attribution"));
        let rows = ranked_settings_search_entries("keybindings json");
        assert_eq!(rows.first().map(|entry| entry.title), Some("Keybindings"));
    }

    #[test]
    fn selecting_a_settings_result_opens_the_section_and_clears_query() {
        let mut s = ShellState::default();
        s.surface = "settings".into();
        s.settings_search_input = rune::TextEdit::new("dark mode");
        select_settings_section(&mut s, "appearance");
        assert_eq!(s.settings_section, "appearance");
        assert!(s.settings_search_input.text.is_empty());
    }
}

#[cfg(test)]
mod terminal_workspace_state_tests {
    use super::*;

    #[test]
    fn terminal_scrollback_is_scoped_by_thread_and_terminal() {
        let mut s = ShellState::default();
        s.append_terminal_output_for("thread-a", "default", "alpha", None);
        s.append_terminal_output_for("thread-a", "dock-terminal", "dock", None);
        s.append_terminal_output_for("thread-b", "default", "beta", None);
        assert_eq!(s.terminal_output_for("thread-a", "default"), "alpha");
        assert_eq!(s.terminal_output_for("thread-a", "dock-terminal"), "dock");
        assert_eq!(s.terminal_output_for("thread-b", "default"), "beta");
    }

    #[test]
    fn terminal_output_sequences_filter_replayed_events() {
        let mut s = ShellState::default();
        s.set_terminal_output_for("thread-a", "default", "alpha".into(), 2);
        assert!(!s.append_terminal_output_for("thread-a", "default", "late", Some(2)));
        assert!(s.append_terminal_output_for("thread-a", "default", "live", Some(3)));
        assert_eq!(s.terminal_output_for("thread-a", "default"), "alphalive");
    }

    #[test]
    fn closing_final_terminal_replaces_id_and_hides_workspace() {
        let mut workspace = state::TerminalWorkspaceState::default();
        workspace.terminal_open = true;
        workspace.has_session = true;
        workspace.workspace_layout = "terminal-only".into();
        workspace.entry_point = "terminal".into();
        close_terminal_in_workspace_state(&mut workspace, "default");
        assert_eq!(workspace.entry_point, "terminal");
        assert!(!workspace.terminal_open);
        assert!(!workspace.has_session);
        assert_eq!(workspace.workspace_layout, "terminal-only");
        assert_eq!(workspace.terminal_ids.len(), 1);
        assert_ne!(workspace.active_terminal_id, "default");
        assert!(workspace.active_terminal_id.starts_with("terminal-"));
        assert_eq!(workspace.terminal_labels_by_id[&workspace.active_terminal_id], "Terminal 1");
    }

    #[test]
    fn closing_nonfinal_terminal_removes_only_that_terminal() {
        let mut workspace = state::TerminalWorkspaceState {
            entry_point: "chat".into(),
            terminal_open: true,
            has_session: true,
            workspace_layout: "both".into(),
            workspace_active_tab: "terminal".into(),
            terminal_ids: vec!["one".into(), "two".into()],
            terminal_labels_by_id: std::collections::HashMap::from([
                ("one".into(), "Terminal 1".into()),
                ("two".into(), "Terminal 2".into()),
            ]),
            active_terminal_id: "one".into(),
        };
        close_terminal_in_workspace_state(&mut workspace, "one");
        assert!(workspace.terminal_open);
        assert_eq!(workspace.terminal_ids, vec!["two".to_string()]);
        assert_eq!(workspace.active_terminal_id, "two");
        assert!(!workspace.terminal_labels_by_id.contains_key("one"));
    }

    #[test]
    fn chat_and_terminal_entrypoint_transitions_match_upstream() {
        let mut workspace = state::TerminalWorkspaceState::default();
        open_thread_terminal_page_state(&mut workspace, Some(true));
        assert_eq!(workspace.entry_point, "terminal");
        assert!(workspace.terminal_open);
        assert_eq!(workspace.workspace_layout, "terminal-only");
        assert_eq!(workspace.workspace_active_tab, "terminal");

        open_thread_chat_page_state(&mut workspace);
        assert_eq!(workspace.entry_point, "chat");
        assert_eq!(workspace.workspace_layout, "both");
        assert_eq!(workspace.workspace_active_tab, "chat");
    }

    #[test]
    fn reopening_terminal_thread_preserves_split_layout() {
        let mut workspace = state::TerminalWorkspaceState {
            entry_point: "terminal".into(),
            workspace_layout: "both".into(),
            ..Default::default()
        };
        open_thread_terminal_page_state(&mut workspace, None);
        assert_eq!(workspace.workspace_layout, "both");
        assert_eq!(workspace.workspace_active_tab, "terminal");
    }

    #[test]
    fn closing_workspace_chat_in_terminal_thread_returns_to_terminal_only() {
        let mut workspace = state::TerminalWorkspaceState {
            entry_point: "terminal".into(),
            terminal_open: true,
            workspace_layout: "both".into(),
            workspace_active_tab: "chat".into(),
            ..Default::default()
        };
        close_workspace_chat_state(&mut workspace);
        assert!(workspace.terminal_open);
        assert_eq!(workspace.workspace_layout, "terminal-only");
        assert_eq!(workspace.workspace_active_tab, "terminal");
    }

    #[test]
    fn workspace_state_serializes_upstream_shaped_camel_case() {
        let workspace = state::TerminalWorkspaceState::default();
        let json = serde_json::to_value(workspace).unwrap();
        assert!(json.get("entryPoint").is_some());
        assert!(json.get("terminalOpen").is_some());
        assert!(json.get("workspaceLayout").is_some());
        assert!(json.get("activeTerminalId").is_some());
    }

    #[test]
    fn terminal_shortcut_prefers_the_selected_thread_project() {
        let mut s = state::ShellState::default();
        s.projects.push(state::ProjectRow {
            id: "first".into(),
            ..Default::default()
        });
        s.projects.push(state::ProjectRow {
            id: "current".into(),
            ..Default::default()
        });
        s.threads.push(state::ThreadRow {
            id: "thread".into(),
            project_id: "current".into(),
            ..Default::default()
        });
        s.selected_thread = Some("thread".into());
        assert_eq!(terminal_thread_target_project(&s).as_deref(), Some("current"));
        s.selected_thread = None;
        assert_eq!(terminal_thread_target_project(&s).as_deref(), Some("first"));
    }

    #[test]
    fn terminal_close_prompt_requires_confirmation_setting_and_activity() {
        let mut s = state::ShellState::default();
        assert!(!should_prompt_for_terminal_close(&s, "thread", "default"));
        s.terminal_activity_running.insert(
            state::ShellState::terminal_storage_key("thread", "default"),
        );
        assert!(should_prompt_for_terminal_close(&s, "thread", "default"));
        s.settings_toggles
            .insert("chats-confirm-terminal".into(), false);
        assert!(!should_prompt_for_terminal_close(&s, "thread", "default"));
    }
}

fn terminal_thread_target_project(s: &ShellState) -> Option<String> {
    s.selected_thread
        .as_deref()
        .and_then(|selected| s.threads.iter().find(|thread| thread.id == selected))
        .map(|thread| thread.project_id.clone())
        .filter(|project_id| s.projects.iter().any(|project| &project.id == project_id))
        .or_else(|| s.projects.first().map(|project| project.id.clone()))
}

fn toggle_dock_pane(s: &mut ShellState, pane: &str) {
    if let Some(at) = s.dock_panes.iter().position(|open| open == pane) {
        s.dock_panes.remove(at);
        if s.dock_active == pane {
            s.dock_active = s.dock_panes.last().cloned().unwrap_or_default();
        }
        return;
    }
    s.dock_panes.push(pane.to_string());
    s.dock_active = pane.to_string();
    if pane == "terminal" {
        let (thread_id, terminal_id) = s.dock_terminal_key();
        if !s.terminal_key_running(&thread_id, &terminal_id) {
            crate::commands::send(crate::commands::ShellCommand::TerminalOpen(false));
        }
    }
    if pane == "sidechat" {
        open_latest_sidechat_for_thread(s);
    }
}

fn dock_sidechat(s: &ShellState, k: &Kit) -> El {
    let Some(selected) = s.selected_thread.clone() else {
        return dock_empty(
            "sidechat",
            "No thread open",
            "Open a thread before starting a side chat.",
            k,
        );
    };
    let sidechats: Vec<state::ThreadRowLite> = s
        .threads
        .iter()
        .filter(|t| t.sidechat_source_thread_id == selected)
        .map(|t| state::ThreadRowLite {
            id: t.id.clone(),
            title: t.title.clone(),
            preview: t.preview.clone(),
            expired: !t.sidechat_expired_at.is_empty(),
            running: matches!(t.turn_status.as_str(), "running" | "in-progress" | "inProgress" | "streaming" | "started"),
        })
        .collect();
    let active = s
        .threads
        .iter()
        .find(|t| t.id == s.sidechat_thread_id)
        .map(|t| state::ThreadRowLite {
            id: t.id.clone(),
            title: t.title.clone(),
            preview: t.preview.clone(),
            expired: !t.sidechat_expired_at.is_empty(),
            running: matches!(t.turn_status.as_str(), "running" | "in-progress" | "inProgress" | "streaming" | "started"),
        });

    let new_label = if s.sidechat_creating { "Starting…" } else { "New" };
    let header = row().key("sidechat-header")
        .w_full()
        .h(36.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(if s.sidechat_thread_id.is_empty() {
            el().key("sidechat-back-empty").w(0.0).into()
        } else {
            el().key("sidechat-back")
                .role("button")
                .label("Back to side chats")
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(text("‹".to_string()).font(type_::TITLE).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    s.sidechat_thread_id.clear();
                    s.sidechat_messages.clear();
                    s.sidechat_loading = false;
                })
                .into()
        })
        .child(
            el().key("sidechat-title-wrap").grow(1.0).min_w(0.0).child(
                text(if let Some(active) = &active { active.title.clone() } else { "Side chats".to_string() })
                    .font(type_::LABEL)
                    .color(k.c.text_base)
                    .truncate(),
            ),
        )
        .child(
            el().key("sidechat-new")
                .role("button")
                .label("Start side chat")
                .px(8.0)
                .py(4.0)
                .radius(6.0)
                .fill(k.c.layer_02)
                .hover_fill(k.c.layer_03)
                .child(text(new_label.to_string()).font(type_::LABEL).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    if !s.sidechat_creating {
                        crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
                    }
                }),
        );

    if s.sidechat_thread_id.is_empty() {
        let mut body = col().key("sidechat-list").w_full().py(6.0).px(6.0).gap(4.0);
        if sidechats.is_empty() {
            body = body.child(
                col().key("sidechat-empty-copy")
                    .w_full()
                    .center()
                    .gap(6.0)
                    .py(34.0)
                    .child(text("No side chats yet").font(type_::TITLE).color(k.c.text_base))
                    .child(
                        text("Ask quick questions alongside this thread without losing its main conversation.")
                            .font(type_::LABEL)
                            .color(k.c.text_muted)
                            .wrap()
                            .max_w(300.0),
                    )
                    .child(
                        el().key("sidechat-empty-start")
                            .role("button")
                            .label("Start side chat")
                            .px(12.0)
                            .py(6.0)
                            .radius(8.0)
                            .fill(k.c.layer_02)
                            .hover_fill(k.c.layer_03)
                            .child(text("Start side chat".to_string()).font(type_::LABEL).color(k.c.text_base))
                            .on_press(|_s: &mut ShellState| {
                                crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
                            }),
                    ),
            );
        } else {
            for sc in sidechats {
                let tid = sc.id.clone();
                let status = if sc.expired { "Expired" } else if sc.running { "Running" } else { "" };
                body = body.child(
                    crate::motion::interactive_row(
                        row().key(format!("sidechat-row-{}", sc.id))
                            .role("button")
                            .label(format!("Open {}", sc.title))
                            .w_full()
                            .px(8.0)
                            .py(7.0)
                            .gap(8.0)
                            .items_center()
                            .radius(8.0)
                            .child(
                                col().key(format!("sidechat-row-copy-{}", sc.id))
                                    .grow(1.0)
                                    .min_w(0.0)
                                    .gap(1.0)
                                    .child(text(sc.title.clone()).font(type_::LABEL).color(k.c.text_base).truncate())
                                    .child(text(if sc.preview.is_empty() { "No replies yet".to_string() } else { sc.preview.clone() }).font(type_::MONO_CAPTION).color(k.c.text_muted).truncate()),
                            )
                            .child(text(status.to_string()).font(type_::MONO_CAPTION).color(if sc.expired { k.c.text_faint } else { crate::theme::c("#0ea5e9") })),
                        k.c.layer_02,
                    )
                    .on_press(move |s: &mut ShellState| {
                        s.sidechat_thread_id = tid.clone();
                        crate::commands::send(crate::commands::ShellCommand::OpenSidechat(tid.clone()));
                    }),
                );
            }
        }
        return col().key("dock-sidechat")
            .w_full()
            .h_full()
            .child(header)
            .child(
                el().key("sidechat-list-scroll")
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(rune::ScrollSpec::default())
                    .child(body),
            )
            .into();
    }

    let mut messages = col().key("sidechat-messages").w_full().px(10.0).py(10.0).gap(14.0);
    if s.sidechat_loading && s.sidechat_messages.is_empty() {
        messages = messages.child(
            text("Loading side chat…".to_string()).font(type_::LABEL).color(k.c.text_muted),
        );
    } else if s.sidechat_messages.is_empty() {
        messages = messages.child(
            text("Ask a quick question about this thread.")
                .font(type_::LABEL)
                .color(k.c.text_muted)
                .wrap(),
        );
    }
    for (i, m) in s.sidechat_messages.iter().enumerate() {
        if m.role == "user" {
            messages = messages.child(
                col().key(format!("sidechat-msg-{i}"))
                    .w_full()
                    .items_end()
                    .child(
                        el().key(format!("sidechat-msg-{i}-bubble"))
                            .max_w(330.0)
                            .min_w(0.0)
                            .fill(user_bubble_fill(s.ui_dark_theme()))
                            .radius(if m.body.contains('\n') || m.body.chars().count() > 48 { 16.0 } else { 20.0 })
                            .px(12.0)
                            .py(8.0)
                            .child(text(m.body.clone()).font(type_::LABEL).color(k.c.text_base).wrap().max_w(310.0)),
                    ),
            );
        } else {
            messages = messages.child(
                col().key(format!("sidechat-msg-{i}"))
                    .w_full()
                    .min_w(0.0)
                    .child(crate::visuals::render_assistant_content(&m.body, &s.visuals, &format!("sidechat-msg-{i}"), s, k)),
            );
        }
    }
    if active.as_ref().is_some_and(|a| a.running) {
        messages = messages.child(
            crate::motion::thinking_shimmer(
                text("Thinking").font(type_::LABEL).color(k.c.text_muted),
            ),
        );
    }

    let expired = active.as_ref().is_some_and(|a| a.expired);
    let composer = if expired {
        col().key("sidechat-expired-composer")
            .w_full()
            .px(10.0)
            .py(10.0)
            .gap(8.0)
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
            .child(
                text("This side chat expired after a period of inactivity.")
                    .font(type_::LABEL)
                    .color(k.c.text_muted)
                    .wrap(),
            )
            .child(
                el().key("sidechat-expired-new")
                    .role("button")
                    .label("Start a new side chat")
                    .px(10.0)
                    .py(5.0)
                    .radius(7.0)
                    .fill(k.c.layer_02)
                    .hover_fill(k.c.layer_03)
                    .child(text("Start a new side chat".to_string()).font(type_::LABEL).color(k.c.text_base))
                    .on_press(|_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::CreateSidechat);
                    }),
            )
            .into()
    } else {
        row().key("sidechat-composer")
            .w_full()
            .px(8.0)
            .py(8.0)
            .gap(6.0)
            .items_end()
            .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
            .child(
                rune::auto_grow(
                    rune::text_input(&s.sidechat_input, type_::BODY)
                        .key("sidechat-input")
                        .label("Side chat composer")
                        .w_full()
                        .placeholder("Ask about this thread…", k.c.text_muted)
                        .on_edit(|s: &mut ShellState| &mut s.sidechat_input)
                        .on_submit(|s: &mut ShellState, _tx| {
                            let text = s.sidechat_input.text.clone();
                            if !text.trim().is_empty() {
                                s.sidechat_input = rune::TextEdit::new("");
                                crate::commands::send(crate::commands::ShellCommand::SendSidechatMessage(text));
                            }
                        }),
                    1,
                    5,
                ).grow(1.0),
            )
            .child(
                el().key("sidechat-send")
                    .role("button")
                    .label("Send side chat message")
                    .size(28.0, 28.0)
                    .radius(999.0)
                    .center()
                    .fill(if s.sidechat_input.text.trim().is_empty() { k.c.layer_02 } else { k.c.text_base })
                    .child(
                        rune::icon(&rune_theme_opencode::icons::ARROW_UP, 13.0)
                            .color(if s.sidechat_input.text.trim().is_empty() { k.c.text_faint } else { k.c.bg_base }),
                    )
                    .on_press(|s: &mut ShellState| {
                        let text = s.sidechat_input.text.clone();
                        if !text.trim().is_empty() {
                            s.sidechat_input = rune::TextEdit::new("");
                            crate::commands::send(crate::commands::ShellCommand::SendSidechatMessage(text));
                        }
                    }),
            )
            .into()
    };

    col().key("dock-sidechat")
        .w_full()
        .h_full()
        .child(header)
        .child(
            el().key("sidechat-transcript")
                .grow(1.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec::stick_bottom())
                .child(messages),
        )
        .child(composer)
        .into()
}

fn dock_pane_body(kind: &str, k: &Kit, active: bool, output: &str, s: &ShellState, thread_id: &str, terminal_id: &str) -> El {
    match kind {
        "mods" => crate::mods_ui::render_mods_dock_pane(s, k),
        "canvas" => col().key("dock-canvas")
            .grow(1.0)
            .center()
            .child(
                col().key("dock-canvas-inner")
                    .items_center()
                    .gap(6.0)
                    .max_w(300.0)
                    .child(
                        text("Synara Design is part of Synara Alto (Pro)")
                            .font(type_::TITLE)
                            .color(k.c.text_base),
                    )
                    .child(
                        text("Upgrade to create design pages and visual documents in your workspace.")
                            .font(type_::LABEL)
                            .color(k.c.text_muted),
                    )
                    .child(el().key("dock-canvas-gap").h(6.0))
                    .child(
                        el().key("dock-canvas-upgrade")
                            .role("button")
                            .label("Upgrade to Alto (Pro)")
                            .px(12.0)
                            .py(5.0)
                            .radius(7.0)
                            .fill(crate::theme::c("#f5f5f5"))
                            .child(
                                text("Upgrade to Alto (Pro)".to_string())
                                    .font(type_::LABEL)
                                    .color(crate::theme::c("#0e0e0e")),
                            )
                            .on_press(|s: &mut ShellState| {
                                s.surface = "settings".into();
                                s.settings_section = "alto".into();
                                crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                            }),
                    ),
            )
            .into(),
        "terminal" => {
            if !active {
                dock_empty("terminal", "No terminal yet", "Start a terminal from a thread to see it here.", k)
            } else {
                crate::dock_terminal(output, k, s, false, thread_id, terminal_id)
            }
        }
        "browser" => dock_browser(s, k),
        "explorer" => dock_explorer(s, k),
        "sidechat" => dock_sidechat(s, k),
        "device" => dock_device(s, k),
        other => dock_empty(other, "Panel", "", k),
    }
}

fn normalize_browser_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Some(trimmed.to_string())
    } else if trimmed.starts_with("localhost") || trimmed.starts_with("127.0.0.1") {
        Some(format!("http://{trimmed}"))
    } else if trimmed.contains('.') && !trimmed.contains(' ') {
        Some(format!("https://{trimmed}"))
    } else {
        None
    }
}

fn browser_page_point(x: f32, y: f32, w: f32, h: f32, frame: &rune::Pixels) -> Option<(f64, f64)> {
    let (fw, fh) = frame.size();
    if fw == 0 || fh == 0 || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let scale = (w / fw as f32).min(h / fh as f32);
    if scale <= 0.0 {
        return None;
    }
    let drawn_w = fw as f32 * scale;
    let drawn_h = fh as f32 * scale;
    let ox = (w - drawn_w) / 2.0;
    let oy = (h - drawn_h) / 2.0;
    let px = (x - ox) / scale;
    let py = (y - oy) / scale;
    if px < 0.0 || py < 0.0 || px > fw as f32 || py > fh as f32 {
        None
    } else {
        Some((px as f64, py as f64))
    }
}

fn browser_key_command(ev: &rune::KeyEvent) -> Option<crate::commands::ShellCommand> {
    use crate::commands::ShellCommand;
    match &ev.key {
        rune::Key::Text(text) if !ev.is_command_chord() => Some(ShellCommand::BrowserInputText(text.clone())),
        rune::Key::Enter if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Enter")),
        rune::Key::Backspace if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Backspace")),
        rune::Key::Delete if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Delete")),
        rune::Key::Left if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Left")),
        rune::Key::Right if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Right")),
        rune::Key::Up if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Up")),
        rune::Key::Down if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Down")),
        rune::Key::Home if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Home")),
        rune::Key::End if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("End")),
        rune::Key::PageUp if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("PageUp")),
        rune::Key::PageDown if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("PageDown")),
        rune::Key::Tab if !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt => Some(ShellCommand::BrowserInputKey("Tab")),
        _ => None,
    }
}

fn dock_browser(s: &ShellState, k: &Kit) -> El {
    let can_back = s.browser_history_idx > 0;
    let can_fwd = !s.browser_history.is_empty() && s.browser_history_idx + 1 < s.browser_history.len();
    let cur_url = s.browser_current_url.clone();
    let cur_url_open = s.browser_current_url.clone();

    let toolbar = row().key("dock-browser-bar")
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(5.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(
            el().key("dock-browser-back")
                .role("button")
                .label("Back")
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("←").font(type_::LABEL).color(if can_back { k.c.text_base } else { k.c.text_faint }))
                .on_press(|s: &mut ShellState| {
                    if s.browser_history_idx > 0 {
                        s.browser_history_idx -= 1;
                        if let Some(u) = s.browser_history.get(s.browser_history_idx).cloned() {
                            s.browser_current_url = u.clone();
                            s.browser_url_input = rune::TextEdit::new(u.clone());
                            s.browser_status = "Loading…".into();
                            crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(u));
                        }
                    }
                }),
        )
        .child(
            el().key("dock-browser-fwd")
                .role("button")
                .label("Forward")
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("→").font(type_::LABEL).color(if can_fwd { k.c.text_base } else { k.c.text_faint }))
                .on_press(|s: &mut ShellState| {
                    if s.browser_history_idx + 1 < s.browser_history.len() {
                        s.browser_history_idx += 1;
                        if let Some(u) = s.browser_history.get(s.browser_history_idx).cloned() {
                            s.browser_current_url = u.clone();
                            s.browser_url_input = rune::TextEdit::new(u.clone());
                            s.browser_status = "Loading…".into();
                            crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(u));
                        }
                    }
                }),
        )
        .child(
            el().key("dock-browser-reload")
                .role("button")
                .label("Reload")
                .px(6.0)
                .py(3.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("↻").font(type_::LABEL).color(k.c.text_muted))
                .on_press(move |s: &mut ShellState| {
                    if !cur_url.is_empty() {
                        s.browser_status = "Loading…".into();
                        crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(cur_url.clone()));
                    }
                }),
        )
        .child(
            row().key("dock-browser-url-wrap")
                .grow(1.0)
                .px(8.0)
                .py(3.0)
                .radius(7.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .items_center()
                .child(
                    rune::text_input(&s.browser_url_input, type_::MONO_CAPTION)
                        .key("dock-browser-url-input")
                        .grow(1.0)
                        .placeholder("http://localhost:3000", k.c.text_faint)
                        .color(k.c.text_base)
                        .on_edit(|s: &mut ShellState| &mut s.browser_url_input)
                        .on_submit(|s: &mut ShellState, _tx| {
                            if let Some(url) = normalize_browser_url(&s.browser_url_input.text) {
                                s.browser_current_url = url.clone();
                                s.browser_url_input = rune::TextEdit::new(url.clone());
                                if s.browser_history_idx + 1 < s.browser_history.len() {
                                    s.browser_history.truncate(s.browser_history_idx + 1);
                                }
                                s.browser_history.push(url.clone());
                                s.browser_history_idx = s.browser_history.len().saturating_sub(1);
                                s.browser_status = "Loading…".into();
                                crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(url));
                            }
                        }),
                ),
        )
        .child(
            el().key("dock-browser-open-ext")
                .role("button")
                .label("Open in external browser")
                .px(7.0)
                .py(3.0)
                .radius(6.0)
                .fill(k.c.layer_02)
                .child(text("↗").font(type_::LABEL).color(k.c.text_base))
                .on_press(move |_s: &mut ShellState| {
                    if !cur_url_open.is_empty() {
                        crate::commands::send(crate::commands::ShellCommand::BrowserOpenNative(cur_url_open.clone()));
                    }
                }),
        );

    let cdp_ok = browserhost_rs::cdp::cdp_available();
    let active_engine_label = if cdp_ok { "Ego Lite" } else { "WKWebView fallback" };
    let engine_bar = row().key("dock-browser-engines")
        .w_full()
        .px(8.0)
        .py(5.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(
            el().key("dock-br-ego-lite")
                .px(8.0)
                .py(2.0)
                .radius(6.0)
                .fill(crate::theme::c("#0169cc").alpha(if s.ui_dark_theme() { 0.20 } else { 0.12 }))
                .border(1.0, crate::theme::c("#0169cc").alpha(0.55))
                .child(
                    text(active_engine_label)
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_base),
                ),
        )
        .child(el().key("dock-br-eng-sp").grow(1.0))
        .child(
            row().key("dock-br-cdp-dot")
                .gap(4.0)
                .items_center()
                .child(
                    el().key("dock-br-cdp-led")
                        .size(6.0, 6.0)
                        .radius(9999.0)
                        .fill(if cdp_ok { crate::theme::c("#22c55e") } else { crate::theme::c("#737373") }),
                )
                .child(
                    text(if cdp_ok { "Obscura headless ready" } else { "WKWebView fallback" })
                        .font(type_::MONO_CAPTION)
                        .color(k.c.text_faint),
                ),
        );

    let body: El = if s.browser_current_url.is_empty() {
        let mut presets = row().key("dock-browser-presets").gap(6.0).items_center();
        for preset in ["http://localhost:3000", "http://localhost:5173", "http://localhost:8080"] {
            let u = preset.to_string();
            presets = presets.child(
                el().key(format!("dock-br-pre-{preset}"))
                    .role("button")
                    .label(preset)
                    .px(8.0)
                    .py(4.0)
                    .radius(7.0)
                    .fill(k.c.layer_01)
                    .border(1.0, k.c.border_base)
                    .hover_fill(k.c.layer_02)
                    .child(text(preset.trim_start_matches("http://")).font(type_::MONO_CAPTION).color(k.c.text_muted))
                    .on_press(move |s: &mut ShellState| {
                        s.browser_current_url = u.clone();
                        s.browser_url_input = rune::TextEdit::new(u.clone());
                        s.browser_history.push(u.clone());
                        s.browser_history_idx = s.browser_history.len().saturating_sub(1);
                        s.browser_status = "Loading…".into();
                        crate::commands::send(crate::commands::ShellCommand::BrowserNavigate(u.clone()));
                    }),
            );
        }
        let engine_hint = if cdp_ok {
            "Ego Lite renders interactive pages via Chrome CDP; Obscura runs headless for background agents."
        } else {
            "Chrome CDP unavailable — using WKWebView fallback for page preview."
        };
        col().key("dock-browser-empty")
            .grow(1.0)
            .w_full()
            .center()
            .gap(8.0)
            .px(18.0)
            .child(text("Preview local dev servers or URLs").font(type_::LABEL).color(k.c.text_base))
            .child(text(engine_hint).font(type_::MONO_CAPTION).color(k.c.text_muted).wrap())
            .child(presets)
            .into()
    } else {
        let viewport: El = if let Some(frame) = s.browser_frame.as_ref() {
            let frame_for_input = frame.clone();
            let frame_for_wheel = frame.clone();
            el().key("dock-browser-cdp-frame")
                .role("application")
                .label("Embedded browser viewport")
                .grow(1.0)
                .w_full()
                .radius(8.0)
                .border(1.0, k.c.border_base)
                .pixels_fit(frame, rune::SurfaceFit::Fit)
                .focusable(true)
                .focus_on_press()
                .on_press(|_s: &mut ShellState| {})
                .on_any_press(move |_s: &mut ShellState, button, p, _tx| {
                    if button != rune::PointerButton::Primary {
                        return;
                    }
                    if let Some((x, y)) = browser_page_point(p.x, p.y, p.w, p.h, &frame_for_input) {
                        crate::commands::send(crate::commands::ShellCommand::BrowserInputClick(x, y));
                    }
                })
                .on_pointer_move_local(|s: &mut ShellState, p, _tx| {
                    s.browser_viewport_size = [p.w, p.h];
                })
                .on_wheel(move |s: &mut ShellState, wheel, _tx| {
                    let [w, h] = s.browser_viewport_size;
                    if w <= 0.0 || h <= 0.0 {
                        return false;
                    }
                    let Some((x, y)) = browser_page_point(wheel.x, wheel.y, w, h, &frame_for_wheel) else {
                        return false;
                    };
                    crate::commands::send(crate::commands::ShellCommand::BrowserInputWheel(x, y, -wheel.dx as f64, -wheel.dy as f64));
                    true
                })
                .on_key(|_s: &mut ShellState, ev, _tx| {
                    if let Some(command) = browser_key_command(ev) {
                        crate::commands::send(command);
                        true
                    } else {
                        false
                    }
                })
                .into()
        } else {
            col().key("dock-browser-preview")
                .grow(1.0)
                .w_full()
                .px(10.0)
                .py(10.0)
                .radius(8.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .scroll(rune::ScrollSpec::default())
                .child(
                    text(if s.browser_preview_text.is_empty() {
                        "Waiting for response…".to_string()
                    } else {
                        s.browser_preview_text.clone()
                    })
                    .font(type_::MONO_CAPTION)
                    .color(k.c.text_muted)
                    .wrap(),
                )
                .into()
        };
        col().key("dock-browser-content")
            .grow(1.0)
            .w_full()
            .px(12.0)
            .py(12.0)
            .gap(8.0)
            .child(
                row().key("dock-browser-meta")
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .child(
                        text(if s.browser_title.is_empty() { s.browser_current_url.clone() } else { s.browser_title.clone() })
                            .font(rune::TextStyle::new(13.0, 600.0))
                            .color(k.c.text_base),
                    )
                    .child(el().key("dock-br-sp").grow(1.0))
                    .child(text(s.browser_status.clone()).font(type_::MONO_CAPTION).color(k.c.text_faint)),
            )
            .child(viewport)
            .into()
    };

    col().key("dock-browser")
        .grow(1.0)
        .w_full()
        .h_full()
        .child(toolbar)
        .child(engine_bar)
        .child(body)
        .into()
}

fn explorer_rows(dir: &std::path::Path, depth: usize, expanded: &[String], k: &Kit, rows: &mut Vec<El>, budget: &mut usize) {
    if depth > 4 || *budget == 0 {
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|e| (e.file_type().map(|t| t.is_file()).unwrap_or(false), e.file_name()));
    for entry in entries {
        if *budget == 0 {
            return;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "target" || name == "node_modules" {
            continue;
        }
        *budget -= 1;
        let path = entry.path();
        let path_key = path.to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let is_open = expanded.iter().any(|p| p == &path_key);
        let indent = 8.0 + depth as f32 * 12.0;
        let key = format!("fx-{path_key}");
        let row = row().key(key)
            .w_full()
            .pl(indent)
            .pr(8.0)
            .py(2.5)
            .gap(5.0)
            .items_center()
            .child(
                rune::icon(
                    if is_dir { &rune_theme_opencode::icons::CHEVRON_DOWN } else { &rune_theme_opencode::icons::FILE_DOCUMENT },
                    if is_dir { 8.0 } else { 10.0 },
                )
                .color(k.c.text_faint),
            )
            .child(
                el().key(format!("fxl-{path_key}")).shrink().child(
                    text(name.clone()).font(type_::MONO_CAPTION).color(k.c.text_base).truncate(),
                ),
            );
        if is_dir {
            let pk = path_key.clone();
            rows.push(
                row.role("button").label(name).on_press(move |s: &mut ShellState| {
                    if let Some(pos) = s.explorer_expanded.iter().position(|p| p == &pk) {
                        s.explorer_expanded.remove(pos);
                    } else {
                        s.explorer_expanded.push(pk.clone());
                    }
                }).into(),
            );
            if is_open {
                explorer_rows(&path, depth + 1, expanded, k, rows, budget);
            }
        } else {
            let pk = path_key.clone();
            rows.push(
                row.role("button")
                    .label(format!("Open {name}"))
                    .hover_fill(k.c.layer_02)
                    .on_press(move |_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::OpenExplorerFile(pk.clone()));
                    })
                    .into(),
            );
        }
    }
}

fn explorer_root(s: &ShellState) -> Option<String> {
    let selected_project = s
        .selected_thread
        .as_deref()
        .and_then(|tid| s.threads.iter().find(|t| t.id == tid))
        .map(|t| t.project_id.clone());
    if let Some(project_id) = selected_project {
        if let Some(root) = s
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.root.clone())
            .filter(|r| !r.is_empty())
        {
            return Some(root);
        }
    }
    s.projects
        .first()
        .map(|p| p.root.clone())
        .filter(|r| !r.is_empty())
}

fn dock_explorer_file(s: &ShellState, k: &Kit) -> El {
    let name = std::path::Path::new(&s.explorer_file_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(s.explorer_file_path.as_str())
        .to_string();
    let dirty = s.explorer_file_input.text != s.explorer_file_original;
    let save_enabled = dirty && !s.explorer_file_saving && !s.explorer_file_truncated;
    let mut save = el().key("explorer-file-save")
        .role("button")
        .label("Save file")
        .px(8.0)
        .py(4.0)
        .radius(6.0)
        .fill(if save_enabled { k.c.text_base } else { k.c.layer_02 })
        .child(
            text(if s.explorer_file_saving { "Saving…" } else { "Save" }.to_string())
                .font(type_::LABEL)
                .color(if save_enabled { k.c.bg_base } else { k.c.text_faint }),
        );
    if save_enabled {
        save = save.on_press(|_s: &mut ShellState| {
            crate::commands::send(crate::commands::ShellCommand::SaveExplorerFile);
        });
    }

    let header = row().key("explorer-file-header")
        .w_full()
        .h(36.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
        .child(
            el().key("explorer-file-back")
                .role("button")
                .label("Back to files")
                .size(24.0, 24.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(text("‹".to_string()).font(type_::TITLE).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| {
                    s.explorer_file_path.clear();
                    s.explorer_file_root.clear();
                    s.explorer_file_input = rune::TextEdit::new("");
                    s.explorer_file_original.clear();
                    s.explorer_file_version.clear();
                    s.explorer_file_loading = false;
                    s.explorer_file_saving = false;
                }),
        )
        .child(
            el().key("explorer-file-title-wrap").grow(1.0).min_w(0.0).child(
                text(name).font(type_::LABEL).color(k.c.text_base).truncate(),
            ),
        )
        .child(save);

    let body: El = if s.explorer_file_loading {
        col().key("explorer-file-loading")
            .grow(1.0)
            .center()
            .child(text("Loading file…".to_string()).font(type_::LABEL).color(k.c.text_muted))
            .into()
    } else {
        let input = rune::text_input(&s.explorer_file_input, type_::MONO_CAPTION)
            .key("explorer-file-input")
            .label("File editor")
            .w_full()
            .on_edit(|s: &mut ShellState| &mut s.explorer_file_input)
            .on_submit(|s: &mut ShellState, _tx| {
                s.explorer_file_input.insert("\n");
            });
        col().key("explorer-file-body")
            .grow(1.0)
            .min_h(0.0)
            .child(if s.explorer_file_truncated {
                row().key("explorer-file-truncated")
                    .w_full()
                    .px(10.0)
                    .py(6.0)
                    .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                    .child(
                        text("Large file truncated; saving is disabled.".to_string())
                            .font(type_::MONO_CAPTION)
                            .color(k.c.text_muted),
                    )
                    .into()
            } else {
                el().key("explorer-file-no-banner").h(0.0).into()
            })
            .child(
                el().key("explorer-editor-scroll")
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(rune::ScrollSpec::default())
                    .child(
                        col().key("explorer-editor-padding")
                            .w_full()
                            .px(10.0)
                            .py(8.0)
                            .child(input),
                    ),
            )
            .into()
    };

    col().key("explorer-file")
        .w_full()
        .h_full()
        .child(header)
        .child(body)
        .into()
}

fn dock_explorer(s: &ShellState, k: &Kit) -> El {
    if !s.explorer_file_path.is_empty() {
        return dock_explorer_file(s, k);
    }
    let root = explorer_root(s);
    let Some(root) = root else {
        return dock_empty("explorer", "No files open", "Open the file explorer from a thread to browse its files.", k);
    };
    let mut rows: Vec<El> = Vec::new();
    let mut budget = 200usize;
    explorer_rows(std::path::Path::new(&root), 0, &s.explorer_expanded, k, &mut rows, &mut budget);
    if rows.is_empty() {
        return dock_empty("explorer", "No files open", "Open the file explorer from a thread to browse its files.", k);
    }
    let mut list = col().key("explorer-list").w_full().py(4.0);
    for r in rows {
        list = list.child(r);
    }
    col().key("explorer-scroll")
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .child(list)
        .into()
}

fn dock_device(s: &ShellState, k: &Kit) -> El {
    let screen_bg = crate::theme::c(if s.ui_dark_theme() { "#000000" } else { "#111114" });
    let bezel_border = crate::theme::c(if s.ui_dark_theme() { "#8e8e93" } else { "#636366" });
    let muted = crate::theme::c("#7a7a80");
    let ctrl_icon = crate::theme::c("#5c5c62");
    col().key("dock-device")
        .grow(1.0)
        .h_full()
        .child(
            row().key("dock-device-bar")
                .w_full()
                .px(14.0)
                .py(9.0)
                .gap(6.0)
                .items_center()
                .border_sides([0.0, 0.0, 0.0, 1.0], k.c.border_base)
                .child(
                    row().key("dock-device-select")
                        .gap(5.0)
                        .items_center()
                        .child(text("Choose a simulator").font(type_::LABEL).color(k.c.text_muted))
                        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 10.0).color(k.c.text_muted)),
                )
                .child(el().key("dock-device-spacer").grow(1.0))
                .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 10.0).color(k.c.text_muted)),
        )
        .child(
            col().key("dock-device-stage")
                .grow(1.0)
                .w_full()
                .center()
                .gap(22.0)
                .py(16.0)
                .child(
                    row().key("dock-device-chassis")
                        .items_center()
                        .child(
                            col().key("dock-device-left-btns")
                                .w(3.0)
                                .h(526.0)
                                .pt(96.0)
                                .gap(12.0)
                                .child(el().key("btn-silent").w(3.0).h(22.0).radius(1.5).fill(bezel_border))
                                .child(el().key("btn-vol-up").w(3.0).h(44.0).radius(1.5).fill(bezel_border))
                                .child(el().key("btn-vol-dn").w(3.0).h(44.0).radius(1.5).fill(bezel_border)),
                        )
                        .child(
                            col().key("dock-device-bezel")
                                .w(252.0)
                                .h(526.0)
                                .radius(44.0)
                                .fill(screen_bg)
                                .border(2.0, bezel_border)
                                .center()
                                .px(28.0)
                                .child(
                                    col().key("dock-device-empty-copy")
                                        .items_center()
                                        .gap(2.0)
                                        .child(text("Choose a simulator to").font(type_::MONO_CAPTION).color(muted))
                                        .child(text("start streaming it here.").font(type_::MONO_CAPTION).color(muted)),
                                ),
                        )
                        .child(
                            col().key("dock-device-right-btns")
                                .w(3.0)
                                .h(526.0)
                                .pt(142.0)
                                .child(el().key("btn-power").w(3.0).h(62.0).radius(1.5).fill(bezel_border)),
                        ),
                )
                .child(
                    row().key("dock-device-controls")
                        .gap(16.0)
                        .items_center()
                        .child(rune::icon(&crate::central_icons::CI_SIDEBAR_LEFT, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_FILE_READ, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_LOADER, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_UNDO, 12.0).color(ctrl_icon))
                        .child(rune::icon(&crate::central_icons::CI_CIRCLE_X, 12.0).color(ctrl_icon)),
                ),
        )
        .into()
}

fn dock_empty(kind: &str, title: &str, body: &str, k: &Kit) -> El {
    col().key(format!("dock-empty-{kind}"))
        .grow(1.0)
        .center()
        .child(
            col().key(format!("dock-empty-{kind}-inner"))
                .items_center()
                .gap(5.0)
                .child(text(title.to_string()).font(type_::TITLE).color(k.c.text_muted))
                .child(text(body.to_string()).font(type_::LABEL).color(k.c.text_faint)),
        )
        .into()
}

fn app_shell(s: &ShellState, k: &Kit, win_w: f32, win_h: f32, env_scale: f32, caption_trailing: f32) -> El {
    let chat_surface = s.surface == "chat";
    // upstream chrome layering (measured on the Electron reference): window
    // chrome #1d1d1d holds the rail and the full-width tab strip; below it the
    // sidebar is #151515 and every content surface lives inside a rounded-top
    // card #111111 with a 1px #262626 border, flush with the window bottom.
    let chrome = crate::theme::c(if s.ui_dark_theme() { "#1d1d1d" } else { "#f7f7f7" });
    let card_fill = crate::theme::c(if s.ui_dark_theme() { "#111111" } else { "#ffffff" });
    let card_border = crate::theme::c(if s.ui_dark_theme() { "#262626" } else { "#e0e0e0" });
    let surface_content: El = if !chat_surface {
        match s.surface.as_str() {
            "inbox" => inbox_surface(s, &k),
            "tasks" => tasks_surface(s, &k),
            "codereview" => codereview_surface(s, &k),
            "automations" => automations_surface(s, s.ui_dark_theme(), &k),
            "hubs" => hubs_surface(s.ui_dark_theme(), &k),
            "plugins" => plugins_surface(s, &k, win_w),
            "design" => design_surface(s, s.ui_dark_theme(), &k),
            "synbot" => synbot_surface(s, &k),
            "settings" => settings_surface(s, &k),
            other => placeholder_surface(other, &k),
        }
    } else {
        col().key("main")
            .grow(1.0)
            .min_h(0.0)
            .child(if s.selected_thread.is_some() && !s.messages.is_empty() {
                transcript(s, &k, win_h)
            } else {
                hero(s, &k, win_w, win_h, env_scale)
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
        .fill(if translucent_sidebar_on(s) { rune::Color::TRANSPARENT } else { chrome })
        .child(tab_bar(s, &k, caption_trailing))
        .child(
            row().key("body")
                .grow(1.0)
                .min_h(0.0)
                .child(rail(s, &k))
                .child(
                    row().key("below-tabs")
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
                                            card_fill
                                        })
                                        .corners([10.0, 10.0, 0.0, 0.0])
                                        .border(1.0, card_border)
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
                                .child(if s.dock_panes.is_empty() {
                                    motion::dock_width_slide(el().key("dock-closed").w(0.0))
                                } else {
                                    motion::dock_width_slide(dock_panel(s, &k))
                                })
                                .child(if s.env_panel_open {
                                    motion::dock_width_slide(env_panel(&k))
                                } else {
                                    motion::dock_width_slide(el().key("env-closed").w(0.0))
                                }),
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
        "composerFocus" => s.prompt.focused,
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
    s.selected_thread = None;
    s.messages.clear();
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
                s.selected_thread = None;
                s.messages.clear();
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
            let mut rt = rune::Runtime::new(s, view, (1200.0, 800.0), rune::Env::new(dark, 2.0));
            for font in bundled_fonts() {
                rt.add_font(*font);
            }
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
                    effort: Some(2),
                    fast_mode: Some(false),
                },
                state::StarredModelPreset {
                    provider: "claude".into(),
                    instance_id: "claude".into(),
                    slug: "claude/claude-sonnet-4-6".into(),
                    effort: Some(2),
                    fast_mode: Some(false),
                },
            ];
            s.projects = vec![state::ProjectRow { id: "p1".into(), name: "Rust-Synara".into(), root: "/Users/devin/repos/Rust-Synara".into(), kind: "project".into(), ..Default::default() }];
            s.threads = vec![
                state::ThreadRow { id: "t1".into(), title: "Frontend 1:1 parity".into(), project_id: "p1".into(), preview: "All surfaces aligned".into(), needs_you: false, needs_reason: String::new(), turn_status: "running".into(), time_display: "2m".into(), provider: "opencode".into(), pinned: false, has_worktree: true, has_fork: false, has_handoff: false, has_pr: true, ..Default::default() },
                state::ThreadRow { id: "t2".into(), title: "Benchmark ANSI cache".into(), project_id: "p1".into(), preview: "166 ns warm hit".into(), needs_you: false, needs_reason: String::new(), turn_status: "completed".into(), time_display: "14m".into(), provider: "claude".into(), pinned: false, has_worktree: false, has_fork: true, has_handoff: false, has_pr: false, ..Default::default() },
            ];
            s
        };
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
            state::ToolRow { tool_call_id: "tc1".into(), tool_name: "shell".into(), label: String::new(), command: "cargo check --manifest-path rust/shell/Cargo.toml".into(), output: "\u{1b}[35mdrwxr-xr-x\u{1b}[0m  \u{1b}[34m4096\u{1b}[0m Dec  7 21:55 \u{1b}[32msrc\u{1b}[0m/\n\u{1b}[35m-rw-r--r--\u{1b}[0m  \u{1b}[34m1240\u{1b}[0m Dec  7 21:50 Cargo.toml\n    Finished `dev` profile [unoptimized] target(s) in 4.20s".into(), status: "completed".into(), created_at: "2026-12-07T21:55:15Z".into() },
            state::ToolRow { tool_call_id: "tc2".into(), tool_name: "file_read".into(), label: String::new(), command: "cat src/visuals.rs".into(), output: String::new(), status: "completed".into(), created_at: "2026-12-07T21:55:18Z".into() },
            state::ToolRow { tool_call_id: "tc3".into(), tool_name: "shell".into(), label: String::new(), command: "git push origin Rune".into(), output: String::new(), status: "inProgress".into(), created_at: "2026-12-07T21:55:34Z".into() },
            state::ToolRow { tool_call_id: "tc4".into(), tool_name: "file_read".into(), label: String::new(), command: "cat src/main.rs".into(), output: String::new(), status: "completed".into(), created_at: "2026-12-07T21:55:36Z".into() },
            state::ToolRow { tool_call_id: "tc5".into(), tool_name: "edit".into(), label: "src/visuals.rs".into(), command: String::new(), output: "+42 -7".into(), status: "completed".into(), created_at: "2026-12-07T21:55:38Z".into() },
            state::ToolRow { tool_call_id: "tc6".into(), tool_name: "shell".into(), label: String::new(), command: "cargo test -q".into(), output: String::new(), status: "failed".into(), created_at: "2026-12-07T21:55:40Z".into() },
        ] };
        s_thread.working = true;
        s_thread.expanded_tool = Some("tc1".into());
        s_thread.expanded_group = Some("tg-0".into());
        s_thread.model_explicit = true;
        s_thread.model_slug = "opencode/deepseek-v4.1-flash".into();
        s_thread.model_name = "DeepSeek V4.1 Flash".into();
        s_thread.fast_mode = true;
        save("thread-dark", s_thread);
        let mut s_picker = base(true);
        s_picker.picker_open = true;
        s_picker.picker_tab = "starred".into();
        s_picker.model_explicit = true;
        s_picker.model_slug = "opencode/deepseek-v4.1-flash".into();
        s_picker.model_name = "DeepSeek V4.1 Flash".into();
        s_picker.fast_mode = true;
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
        poll: Some(terminal_search_poll),
        ..AppSpec::new("Synara", (1320.0, 820.0), init_state, view)
    };
    fn app_keys(s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
        if s.feedback_open {
            let bare = !ev.mods.logo && !ev.mods.ctrl && !ev.mods.alt;
            if ev.key == rune::Key::Escape && bare && !ev.mods.shift {
                close_feedback_dialog(s);
                return true;
            }
            return false;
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
                restore_default_settings(s);
                tx.set_color_scheme(rune::ColorScheme::System);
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
            };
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
        if s.sidebar_palette_open {
            let row_count = sidebar_palette_rows(s).len();
            if ev.key == rune::Key::Down && row_count > 0 {
                s.sidebar_palette_selected = (s.sidebar_palette_selected + 1) % row_count;
                return true;
            }
            if ev.key == rune::Key::Up && row_count > 0 {
                s.sidebar_palette_selected =
                    (s.sidebar_palette_selected + row_count - 1) % row_count;
                return true;
            }
            if ev.key == rune::Key::Enter {
                let browsing = sidebar_palette_is_browse_query(s.sidebar_palette_input.text.trim());
                if browsing {
                    let rows = sidebar_palette_rows(s);
                    let highlighted_is_browse = rows
                        .get(s.sidebar_palette_selected.min(rows.len().saturating_sub(1)))
                        .map(|row| matches!(row.target, SidebarPaletteTarget::BrowseUp | SidebarPaletteTarget::Folder(_)))
                        .unwrap_or(false);
                    let highlighted_is_folder = rows
                        .get(s.sidebar_palette_selected.min(rows.len().saturating_sub(1)))
                        .map(|row| matches!(row.target, SidebarPaletteTarget::Folder(_)))
                        .unwrap_or(false);
                    if ((ev.mods.cmd || ev.mods.ctrl) && highlighted_is_folder) || !highlighted_is_browse {
                        submit_sidebar_palette_browse_project(s);
                    } else {
                        activate_sidebar_palette_selection_tx(s, tx);
                    }
                } else {
                    activate_sidebar_palette_selection_tx(s, tx);
                }
                return true;
            }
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
            if s.picker_open { s.picker_open = false; closed = true; }
            if s.more_menu_open { s.more_menu_open = false; closed = true; }
            if s.sidebar_surface_menu_open { s.sidebar_surface_menu_open = false; closed = true; }
            if s.sidebar_palette_open { close_sidebar_palette(s); closed = true; }
            if s.sidebar_search_open { s.sidebar_search_open = false; closed = true; }
            if s.runtime_menu_open { s.runtime_menu_open = false; closed = true; }
            if s.default_account_menu_open { s.default_account_menu_open = false; closed = true; }
            if s.extras_menu_open { s.extras_menu_open = false; closed = true; }
            if s.account_popover_open { s.account_popover_open = false; closed = true; }
            if s.thread_menu.is_some() { s.thread_menu = None; closed = true; }
            if s.rename_thread.is_some() { s.rename_thread = None; closed = true; }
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
        if s.picker_open {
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
                s.selected_thread = None;
                s.messages.clear();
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
    let app = App::new(spec)
        .chrome(rune::Chrome {
            full_size_content: true,
            traffic_lights: Some((16.0, 15.0)),
            drag_regions: false,
        })
        .window_options(win_opts)
        .color_scheme(match startup_theme_mode().as_str() {
            "light" => rune::ColorScheme::Light,
            "dark" => rune::ColorScheme::Dark,
            _ => rune::ColorScheme::System,
        })
        .prewarm_effects(rune::PrewarmEffects::BACKDROP_BLUR)
        .on_focus(|s: &mut ShellState, focused, _tx| {
            s.window_focused = focused;
            if focused && s.surface == "plugins" && s.plugins_tab != "mods" {
                crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
            }
            if focused && s.keybindings_loaded {
                crate::commands::send(crate::commands::ShellCommand::RefreshKeybindings);
            }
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
        init_state()
    });
    rune::set_app_id("dev.synara.shell");
    #[cfg(target_os = "windows")]
    rune::set_app_icon_resource(1);
    rune::fast_exit(crate::backend::shutdown_managed_backend);
    app.run();
}
