use crate::accounts::{DEFAULT_NEW_CHAT_PROVIDER, USER_PROVIDER_KINDS, save_disabled_providers};
use crate::{ShellState, TextEdit, state};
use crate::shortcut_recorder::shortcut_catalog_rows;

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

pub(super) fn save_theme_mode(mode: &str) {
    let path = theme_mode_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, mode);
}

fn appearance_settings_path() -> std::path::PathBuf {
    crate::desktop_identity::configured_home_dir().join("appearance-settings.json")
}

fn appearance_choice_index(value: Option<&str>, options: &[&str], fallback: usize) -> usize {
    value
        .and_then(|choice| options.iter().position(|option| *option == choice))
        .unwrap_or(fallback)
}

fn read_appearance_settings(
    value: &serde_json::Map<String, serde_json::Value>,
) -> (usize, usize, usize, u8, u16, String) {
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

pub(super) fn set_backdrop_intensity(s: &mut ShellState, value: f64, persist: bool) {
    let snapped = ((value / 5.0).round() * 5.0).clamp(10.0, 100.0);
    let next = snapped as u8;
    if s.appearance_bg_intensity != next {
        s.appearance_bg_intensity = next;
    }
    if persist {
        save_appearance_settings(s);
    }
}

#[derive(Default)]
pub(super) struct ThemeFonts {
    pub ui: TextEdit,
    pub code: TextEdit,
}

// System mode follows the OS while the app is running. Reapply the families
// only when the effective theme changes or a font preference was edited.
pub(super) fn sync_theme_fonts(s: &mut ShellState, tx: &mut rune::Tx) {
    let slot = usize::from(s.ui_dark_theme());
    if s.applied_font_slot == Some(slot) {
        return;
    }
    let fonts = &s.theme_fonts[slot];
    let ui = fonts.ui.text.trim();
    let code = fonts.code.text.trim();
    let system_ui = s.settings_toggles.get("system-ui-font") == Some(&true);
    tx.set_font_families(
        if system_ui || ui.is_empty() { ".AppleSystemUIFont" } else { ui },
        if code.is_empty() { "ui-monospace" } else { code },
    );
    s.applied_font_slot = Some(slot);
}

pub(super) fn save_appearance_settings(s: &ShellState) {
    let mut object = read_settings_file_object();
    #[cfg(target_os = "macos")]
    object.insert("appSnapShortcut".into(), crate::appsnap::shortcut_setting(s));
    for (variant, fonts) in ["light", "dark"].into_iter().zip(&s.theme_fonts) {
        object.insert(format!("{variant}ThemeFonts"), serde_json::json!({
            "ui": fonts.ui.text.trim(), "code": fonts.code.text.trim(),
        }));
    }
    object.insert("canvasDockInspector".into(), serde_json::json!(s.canvas.dock_inspector));
    object.insert("canvasListView".into(), serde_json::json!(s.canvas_library.list_view));
    object.insert("timestampFormat".into(), serde_json::json!(s.general.timestamp_format));
    object.insert("followUpBehavior".into(), serde_json::json!(s.general.follow_up));
    object.insert("railUsageInstanceIds".into(), serde_json::json!(s.rail_usage.ids));
    object.insert("railUsageWindow".into(), s.rail_usage.window.into());
    object.insert("voiceEnterBehavior".into(), s.general.voice_enter.into());
    object.insert("sidebarProjectSortOrder".into(), s.general.project_order.into());
    object.insert("sidebarThreadSortOrder".into(), s.general.thread_order.into());
    object.insert("chatFontSizePx".into(), serde_json::json!(s.chat_font_size_px));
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

pub(crate) fn acknowledge_release() {
    let mut object = read_settings_file_object();
    object.insert("lastSeenVersion".into(), crate::desktop_identity::version().into());
    write_settings_file_object(object);
}

pub(super) fn apply_startup_appearance(s: &mut ShellState) {
    let object = read_settings_file_object();
    s.releases.start(object.get("lastSeenVersion").and_then(|v| v.as_str()));
    apply_settings_object(s, &object);
    s.restore_navigation = true;
    s.thread_visits = serde_json::from_value(object.get("threadVisits").cloned().unwrap_or_default()).unwrap_or_default();
    s.recent_views = serde_json::from_value(object.get("recentViews").cloned().unwrap_or_default()).unwrap_or_default();
    s.split_chat.layout = serde_json::from_value(object.get("splitChat").cloned().unwrap_or_default()).unwrap_or_default();
    s.space_threads = serde_json::from_value(object.get("spaceThreads").cloned().unwrap_or_default()).unwrap_or_default();
    s.space_projects = serde_json::from_value(object.get("spaceProjects").cloned().unwrap_or_default()).unwrap_or_default();
    s.active_space_id = object.get("activeSpaceId").and_then(|id| id.as_str()).map(str::to_owned);
    for (key, values) in [("openThreadTabs", &mut s.thread_tabs), ("railPins", &mut s.rail_pins), ("projectOrder", &mut s.sidebar_order.manual)] {
        if let Some(ids) = object.get(key).and_then(|ids| ids.as_array()) {
            let mut seen = std::collections::HashSet::new();
            *values = ids.iter().filter_map(|id| id.as_str())
                .filter(|id| !id.is_empty() && seen.insert(*id)).map(str::to_owned).collect();
        }
    }
}

fn apply_settings_object(s: &mut ShellState, object: &serde_json::Map<String, serde_json::Value>) {
    let (density, chat_width, backdrop, intensity, terminal_font_size, terminal_font_family) =
        read_appearance_settings(object);
    s.settings_toggles = default_layout_toggles();
    merge_settings_toggles_from_object(&mut s.settings_toggles, object);
    s.rail_usage.load(object, &s.settings_toggles);
    #[cfg(target_os = "macos")]
    crate::appsnap::load_shortcut(s, object.get("appSnapShortcut"));
    s.general.voice_enter = if object.get("voiceEnterBehavior").is_some_and(|v| v == "send") {
        "send"
    } else {
        "stop"
    };
    for (variant, fonts) in ["light", "dark"].into_iter().zip(&mut s.theme_fonts) {
        let stored = object.get(&format!("{variant}ThemeFonts"));
        let field = |key: &str| {
            TextEdit::new(stored.and_then(|v| v.get(key)).and_then(|v| v.as_str()).unwrap_or_default())
        };
        fonts.ui = field("ui");
        fonts.code = field("code");
    }
    s.applied_font_slot = None;
    s.canvas.dock_inspector = object.get("canvasDockInspector").and_then(serde_json::Value::as_bool).unwrap_or(false);
    s.canvas_library.list_view = object.get("canvasListView").and_then(serde_json::Value::as_bool).unwrap_or(false);
    use crate::general::Menu;
    s.general.project_order = Menu::ProjectOrder.read_key(object.get("sidebarProjectSortOrder").and_then(serde_json::Value::as_str));
    s.general.thread_order = Menu::ThreadOrder.read_key(object.get("sidebarThreadSortOrder").and_then(serde_json::Value::as_str));
    s.general.follow_up = match object.get("followUpBehavior").and_then(serde_json::Value::as_str) {
        Some("steer") => "steer",
        _ => "queue",
    };
    s.general.timestamp_format = match object.get("timestampFormat").and_then(serde_json::Value::as_str) {
        Some("12-hour") => "12-hour",
        Some("24-hour") => "24-hour",
        _ => "locale",
    };
    s.chat_font_size_px = object.get("chatFontSizePx")
        .and_then(serde_json::Value::as_f64)
        .map(|size| crate::type_scale::normalize_size(size.round() as i32))
        .unwrap_or(crate::type_scale::DEFAULT_SIZE);
    s.appearance_density = density;
    s.appearance_chat_width = chat_width;
    s.appearance_bg_style = backdrop;
    s.appearance_bg_intensity = intensity;
    s.terminal_font_size_px = terminal_font_size;
    s.terminal_font_size_input = TextEdit::new(terminal_font_size.to_string());
    s.terminal_font_family_input = TextEdit::new(terminal_font_family);
    let (default_provider, default_provider_instance_id) = read_new_chat_default_from_object(object);
    s.default_provider = default_provider;
    s.default_provider_instance_id = default_provider_instance_id;
    let (sticky_model_selections, sticky_active_instance_id) = read_sticky_model_selections_from_object(object);
    s.sticky_model_selections = sticky_model_selections;
    s.sticky_active_instance_id = sticky_active_instance_id;
    s.thread_model_options = read_thread_model_options_from_object(object);
    s.starred = read_starred_models_from_object(object);
}

pub(super) fn startup_theme_mode() -> String {
    if let Ok(value) = std::env::var("SYNARA_FORCE_DARK") {
        return if value == "1" { "dark".to_string() } else { "light".to_string() };
    }
    load_theme_mode()
}

pub(super) fn apply_startup_theme(s: &mut ShellState) {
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

pub(super) fn color_scheme_for_theme_mode(mode: &str) -> rune::ColorScheme {
    match mode {
        "light" => rune::ColorScheme::Light,
        "dark" => rune::ColorScheme::Dark,
        _ => rune::ColorScheme::System,
    }
}

pub(super) fn assign_theme_mode(s: &mut ShellState, mode: &str) {
    if !matches!(mode, "system" | "light" | "dark") {
        return;
    }
    s.theme_mode = mode.to_string();
    s.dark_theme = theme_mode_is_dark(mode);
}

pub(super) fn set_theme_mode_preference(s: &mut ShellState, tx: &mut rune::Tx, mode: &str) {
    if !matches!(mode, "system" | "light" | "dark") {
        return;
    }
    assign_theme_mode(s, mode);
    save_theme_mode(&s.theme_mode);
    tx.set_color_scheme(color_scheme_for_theme_mode(mode));
}

pub(super) fn shortcut_any_customized(s: &ShellState) -> bool {
    s.keybindings_loaded
        && shortcut_catalog_rows().iter().any(|(command, _, _, _)| {
            !crate::keybindings::command_matches_defaults(
                &s.keybindings,
                &s.default_keybindings,
                command,
            )
        })
}

pub(super) fn settings_restore_changed_labels(s: &ShellState) -> Vec<&'static str> {
    let mut labels = Vec::new();
    #[cfg(target_os = "macos")]
    if s.appsnap.shortcut.is_some() {labels.push("AppSnap shortcut");}
    use crate::general::Menu;
    for menu in [Menu::TitleWords, Menu::ProjectOrder, Menu::ThreadOrder] {
        if menu.current(s).0 != menu.default_key() {
            labels.push(menu.title());
        }
    }
    if s.general.git_model_changed() {
        labels.push("Git writing model");
    }
    if s.general.writing_changed() {
        labels.push("Source control writing style");
    }
    if s.general.default_mode != "local" {
        labels.push("New threads");
    }
    if s.general.power_index != 2 {
        labels.push("Keep computer awake");
    }
    if s.general.timestamp_format != "locale" {
        labels.push("Time format");
    }
    if s.general.follow_up != "queue" {
        labels.push("Follow-up behavior");
    }
    if s.general.sidechat_expiry != 0 {
        labels.push("Side chat expiry");
    }
    if s.theme_mode != "system" {
        labels.push("Theme");
    }
    if s.appearance_bg_style != 0 {
        labels.push("Empty chat background");
    }
    if s.appearance_bg_intensity != 100 {
        labels.push("Backdrop intensity");
    }
    if s.theme_fonts.iter().any(|fonts| !fonts.ui.text.is_empty() || !fonts.code.text.is_empty()) {
        labels.push("Theme fonts");
    }
    if s.chat_font_size_px != crate::type_scale::DEFAULT_SIZE {
        labels.push("Base font size");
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
        ("chats-suggestions", "Show suggestions"),
        ("usage-rate-warnings", "Rate limit warnings"),
        ("trail-sound", "Message trail sound"),
        ("appsnap-sound", "AppSnap capture sound"),
        ("quit-ask", "Ask before quitting"),
        ("quit-resume", "Resume chats automatically"),
        ("appsnap-enabled", "Enable AppSnap"),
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
        ("wt-fetch", "Fetch before creating worktrees"),
        ("wt-delete-on-archive", "Delete worktree on archive"),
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
    if toggle_changed(&["chats-effort-bars", "chats-effort-label"]) {
        labels.push("Effort in the composer");
    }
    if s.rail_usage.window != "both" {
        labels.push("Sidebar usage rings");
    }
    if s.general.voice_enter != "stop" {
        labels.push("Enter while dictating");
    }
    if s.rail_usage.ids != ["codex", "claudeAgent"] || toggle_changed(&[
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

pub(super) fn apply_default_settings_state(s: &mut ShellState) {
    s.recovery.expanded = false;
    #[cfg(target_os = "macos")]
    {
        crate::appsnap::reset(s);
        s.appsnap.shortcut = None;
    }
    s.general.project_order = crate::general::Menu::ProjectOrder.default_key();
    s.general.thread_order = crate::general::Menu::ThreadOrder.default_key();
    s.sidebar_order.held.clear();
    s.general.timestamp_format = "locale";
    s.general.follow_up = "queue";
    s.general.voice_enter = "stop";
    s.rail_usage.reset_preferences();
    s.general.menu = None;
    s.theme_mode = "system".to_string();
    s.dark_theme = crate::system_dark_mode();
    s.chat_font_size_px = crate::type_scale::DEFAULT_SIZE;
    s.theme_fonts = Default::default();
    s.applied_font_slot = None;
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

pub(super) fn font_smoothing(s: &ShellState) -> rune::FontSmoothing {
    // WebKit's "antialiased" uses grayscale glyphs without CoreText outline dilation.
    if cfg!(target_os = "macos") && s.settings_toggles.get("font-smoothing") == Some(&true) {
        rune::FontSmoothing::Off
    } else {
        rune::FontSmoothing::default()
    }
}

pub(super) fn restore_default_settings(s: &mut ShellState, tx: &mut rune::Tx) {
    let had_disabled_providers = !s.disabled_providers.is_empty();
    let rollback_disabled_providers = s.disabled_providers.clone();
    if s.general.writing_changed() {
        s.general.reset_writing();
    }
    if s.general.git_model_changed() {
        crate::general::reset_git_model(s);
    }
    if s.settings_toggles.get("models-attribution") == Some(&false) {
        update_attribution(true);
    }
    s.general.restore_server_defaults();
    apply_default_settings_state(s);
    tx.set_font_smoothing(font_smoothing(s));
    tx.set_color_scheme(rune::ColorScheme::System);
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

pub(super) fn default_layout_toggles() -> std::collections::HashMap<String, bool> {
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
        ("chats-effort-label", true),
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
        #[cfg(target_os = "macos")]
        ("notch-island", true),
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
        ("quit-ask", true),
        ("quit-resume", true),
        ("appsnap-enabled", false),
        ("models-attribution", true),
        ("privacy-error-reports", false),
        ("privacy-usage-stats", false),
        ("wt-fetch", true),
        ("wt-delete-on-archive", false),
        ("trail-sound", false),
        ("system-ui-font", true),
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
        "chats-effort-label" => "composerEffortLabel",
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
        #[cfg(target_os = "macos")]
        "notch-island" => "notchIslandEnabled",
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
        "quit-ask" => "askBeforeQuitting",
        "quit-resume" => "resumeChatsAfterQuit",
        "appsnap-enabled" => "enableAppSnap",
        "models-attribution" => "gitAttributionEnabled",
        "privacy-error-reports" => "shareErrorReports",
        "privacy-usage-stats" => "shareUsageStatistics",
        "wt-fetch" => "fetchBeforeCreatingWorktree",
        "wt-delete-on-archive" => "archiveDeletesOrphanedWorktree",
        "trail-sound" => "messageTrailSoundEnabled",
        "system-ui-font" => "systemUiFont",
        "font-smoothing" => "enableNativeFontSmoothing",
        _ => return None,
    })
}

pub(super) fn save_navigation(s: &ShellState) {
    if cfg!(test) {
        return;
    }
    let mut object = read_settings_file_object();
    object.insert("threadVisits".into(), serde_json::json!(s.thread_visits));
    object.insert("projectOrder".into(), serde_json::json!(s.sidebar_order.manual));
    object.insert("recentViews".into(), serde_json::json!(s.recent_views));
    object.insert("splitChat".into(), serde_json::json!(s.split_chat.layout));
    object.insert("spaceThreads".into(), serde_json::json!(s.space_threads));
    object.insert("spaceProjects".into(), serde_json::json!(s.space_projects));
    object.insert("activeSpaceId".into(), serde_json::json!(s.active_space_id));
    object.insert("openThreadTabs".into(), serde_json::json!(s.thread_tabs));
    object.insert("railPins".into(), serde_json::json!(s.rail_pins));
    write_settings_file_object(object);
}

fn read_settings_file_object() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read_to_string(appearance_settings_path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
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

pub(super) fn read_new_chat_default_from_object(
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

pub(super) fn insert_new_chat_default_into_object(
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

pub(super) fn save_new_chat_default(provider: &str, instance_id: &str) {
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

pub(super) fn read_sticky_model_selections_from_object(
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
            let options = raw
                .get("options")
                .filter(|value| value.is_object())
                .cloned();
            selections.insert(
                instance_id.clone(),
                state::StickyModelSelection {
                    provider: provider.to_string(),
                    instance_id,
                    slug,
                    options,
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

pub(super) fn insert_sticky_model_selections_into_object(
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
        let mut row = serde_json::json!({
            "provider": selection.provider,
            "instanceId": selection.instance_id,
            "model": selection.slug,
        });
        if let Some(options) = crate::model_options::strip_nonsticky_options(
            &selection.provider,
            selection.options.as_ref(),
        ) {
            row["options"] = options;
        }
        persisted.insert(key.clone(), row);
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

fn same_starred_preset(
    left: &state::StarredModelPreset,
    right: &state::StarredModelPreset,
) -> bool {
    left.provider == right.provider
        && left.instance_id == right.instance_id
        && left.slug == right.slug
        && left.effort == right.effort
        && left.fast_mode == right.fast_mode
        && left.service_tier == right.service_tier
        && left.thinking == right.thinking
}

pub(super) fn read_starred_models_from_object(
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
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let fast_mode = raw.get("fastMode").and_then(serde_json::Value::as_bool);
        let service_tier = raw
            .get("serviceTier")
            .and_then(serde_json::Value::as_str)
            .filter(|value| *value == "ultrafast")
            .map(str::to_string);
        let thinking = raw.get("thinking").and_then(serde_json::Value::as_bool);
        let preset = state::StarredModelPreset {
            provider: provider.to_string(),
            instance_id,
            slug,
            effort,
            fast_mode,
            service_tier,
            thinking,
        };
        if !presets.iter().any(|existing| same_starred_preset(existing, &preset)) {
            presets.push(preset);
        }
    }
    presets
}

pub(super) fn insert_starred_models_into_object(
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
                    .as_deref()
                    .map(|value| serde_json::Value::String(value.to_string()))
                    .unwrap_or(serde_json::Value::Null),
            );
            row.insert(
                "fastMode".into(),
                preset
                    .fast_mode
                    .map(serde_json::Value::Bool)
                    .unwrap_or(serde_json::Value::Null),
            );
            if let Some(service_tier) = preset.service_tier.as_deref() {
                row.insert("serviceTier".into(), serde_json::json!(service_tier));
            }
            row.insert(
                "thinking".into(),
                preset
                    .thinking
                    .map(serde_json::Value::Bool)
                    .unwrap_or(serde_json::Value::Null),
            );
            serde_json::Value::Object(row)
        })
        .collect();
    object.insert("starredModels".into(), serde_json::Value::Array(rows));
}

pub(super) fn save_starred_models(s: &ShellState) {
    let mut object = read_settings_file_object();
    insert_starred_models_into_object(&mut object, &s.starred);
    write_settings_file_object(object);
}

pub(super) fn read_thread_model_options_from_object(
    object: &serde_json::Map<String, serde_json::Value>,
) -> std::collections::BTreeMap<
    String,
    std::collections::BTreeMap<String, serde_json::Value>,
> {
    let mut result = std::collections::BTreeMap::new();
    let Some(by_thread) = object
        .get("threadModelOptionsByThreadId")
        .and_then(serde_json::Value::as_object)
    else {
        return result;
    };
    for (thread_id, instances) in by_thread {
        let thread_id = thread_id.trim().to_string();
        let Some(instances) = instances.as_object() else {
            continue;
        };
        if thread_id.is_empty() {
            continue;
        }
        let mut by_instance = std::collections::BTreeMap::new();
        for (instance_id, options) in instances {
            let instance_id = instance_id.trim().to_string();
            if !instance_id.is_empty() && options.is_object() {
                by_instance.insert(instance_id, options.clone());
            }
        }
        if !by_instance.is_empty() {
            result.insert(thread_id, by_instance);
        }
    }
    result
}

pub(super) fn insert_thread_model_options_into_object(
    object: &mut serde_json::Map<String, serde_json::Value>,
    thread_options: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, serde_json::Value>,
    >,
) {
    if thread_options.is_empty() {
        object.remove("threadModelOptionsByThreadId");
        return;
    }
    let rows = thread_options
        .iter()
        .map(|(thread_id, instances)| {
            (
                thread_id.clone(),
                serde_json::Value::Object(
                    instances
                        .iter()
                        .map(|(instance_id, options)| {
                            (instance_id.clone(), options.clone())
                        })
                        .collect(),
                ),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    object.insert(
        "threadModelOptionsByThreadId".to_string(),
        serde_json::Value::Object(rows),
    );
}

pub(crate) fn save_sticky_model_selections(s: &ShellState) {
    let mut object = read_settings_file_object();
    insert_sticky_model_selections_into_object(
        &mut object,
        &s.sticky_model_selections,
        &s.sticky_active_instance_id,
    );
    insert_thread_model_options_into_object(&mut object, &s.thread_model_options);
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

pub(super) fn save_settings_toggles(
    toggles: &std::collections::HashMap<String, bool>,
) {
    let mut object = read_settings_file_object();
    insert_settings_toggles_into_object(toggles, &mut object);
    write_settings_file_object(object);
}

fn update_attribution(enabled: bool) {
    crate::commands::send(crate::commands::ShellCommand::UpdateGeneral(
        serde_json::json!({"gitAttributionEnabled":enabled}),
    ));
}

pub(super) fn toggle_setting_key(s: &mut ShellState, key: &str) {
    if key == "chats-move-top" {
        s.sent_anchor = None;
    }
    if key == "chats-fold" {
        s.expanded_turns.clear();
    }
    if key == "layout-working-top" {
        s.sidebar_order.held.clear();
    }
    let current = s.settings_toggles.get(key).copied().unwrap_or(false);
    #[cfg(target_os = "macos")]
    if key == "appsnap-enabled" {
        if !current {
            crate::appsnap::check(s,crate::appsnap::Check::Enable);
            return;
        }
        crate::appsnap::reset(s);
    }
    if key == "models-attribution" {
        s.settings_toggles.insert(key.to_string(), !current);
        update_attribution(!current);
        return;
    }
    s.settings_toggles.insert(key.to_string(), !current);
    save_settings_toggles(&s.settings_toggles);
}

#[cfg(test)]
mod settings_toggle_persistence_tests;
