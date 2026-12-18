pub(crate) mod analytics;
pub(crate) mod connectors;
pub(crate) mod integrations;
pub(crate) mod recovery;
pub(crate) mod worktrees;
pub(crate) mod releases;
pub(crate) mod account_editor;
mod profile;
use crate::workspace_sidebar::usage;
pub(crate) mod skills;
use crate::general::{self, Menu};
use crate::accounts::{
    DEFAULT_NEW_CHAT_PROVIDER, new_chat_account_label, new_chat_account_options,
    provider_display_name, provider_enabled, reset_default_new_chat_account,
    selected_new_chat_account, set_default_new_chat_account, toggle_provider_enabled,
};
use crate::claude_settings::{
    claude_artifacts_setting_row, claude_binary_path_setting_row,
    claude_cache_resume_setting_row, claude_home_path_setting_row,
};
use crate::{
    Color, El, Kit, ShellState, TextEdit, col, el, motion, row, state,
    text, type_,
};
use crate::plugin_library::{
    plugin_library_normalize_text, plugin_library_preferred_provider, plugin_library_ranked,
};
use crate::preferences::{
    restore_default_settings, save_appearance_settings, save_settings_toggles,
    set_backdrop_intensity, set_theme_mode_preference, settings_restore_changed_labels,
    shortcut_any_customized, toggle_setting_key,
};
use crate::shortcut_recorder::{set_row_shortcut, shortcut_catalog_rows};
use crate::terminal_workspace::apply_terminal_font_metrics;
use crate::workspace_sidebar::{translucent_sidebar_on, wrap_vibrant_sidebar};

pub(super) fn setting_row_anchor_id(title: &str) -> String {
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
pub(super) struct SettingsSearchEntry {
    pub(super) section: &'static str,
    pub(super) section_label: &'static str,
    pub(super) title: &'static str,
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

pub(super) fn settings_search_entries() -> &'static [SettingsSearchEntry] {
    &[
        settings_entry!("profile", "Profile", "Profile", "tokens prompts streak skills activity", "Your stats."),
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
        settings_entry!("layout", "Layout", "Project order", "manual recently active added sidebar", "Controls how projects are arranged in the main sidebar."),
        settings_entry!("layout", "Layout", "Thread order", "recently active newest first sidebar", "Controls how threads are arranged inside each project in the main sidebar."),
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
        settings_entry!("chats", "Chats", "Effort in the composer", "reasoning effort bars name model scroll click", "Show reasoning effort next to the model as bars, its name, or both."),
        settings_entry!("chats", "Chats", "Diff line wrapping", "wrap diff lines by default", "Set the default wrap state when the diff panel opens."),
        settings_entry!("chats", "Chats", "Confirm thread archive", "ask before archiving thread safety confirmation", "Ask before archiving a thread."),
        settings_entry!("chats", "Chats", "Confirm thread deletion", "ask before deleting thread chat history safety confirmation", "Ask before deleting a thread and its chat history."),
        settings_entry!("chats", "Chats", "Confirm terminal tab close", "ask before closing terminal tab clearing history safety confirmation", "Ask before closing a terminal tab and clearing its history."),
        settings_entry!("notifications", "Notifications", "Activity toasts", "in app toast chat managed terminal agent finishes needs input", "Show an in-app toast when a chat or managed terminal agent finishes or needs input."),
        settings_entry!("notifications", "Notifications", "Desktop notifications", "os notification background terminal agent finish input", "Show an OS notification when a chat or managed terminal agent finishes or needs input."),
        settings_entry!("notifications", "Notifications", "Wait for subagents", "background subagents finished alert", "Alert once the agent and all of its background subagents have finished."),
        #[cfg(target_os = "macos")]
        settings_entry!("notifications", "Notifications", "Notch island", "dynamic island notch status working approval", "Show chat activity at the top of the screen."),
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
        settings_entry!("providers", "Providers", "Claude binary path", "claude binary path cli executable command", "Leave blank to use claude from your PATH."),
        settings_entry!("providers", "Providers", "Claude HOME path", "claude home directory config account", "Optional HOME directory for this Claude account."),
        settings_entry!("providers", "Providers", "Artifacts and /slides", "claude artifacts design slides artifact commands", "Let Claude publish /slides artifacts and open /design in Synara Design."),
        settings_entry!("providers", "Providers", "Ask before resuming a long idle session", "claude cache cold resume summary 70 minutes 100k tokens", "Hold a message before resuming a large long-idle Claude session and offer a summary."),
        settings_entry!("providers", "Providers", "OpenCode", "opencode cli agent provider", "Configure OpenCode."),
        settings_entry!("providers", "Providers", "Command Code", "command code cli agent provider", "Configure Command Code."),
        settings_entry!("models", "Models", "Source control writing style", "repository conventional commits custom instructions", "How to write change descriptions."),
        settings_entry!("models", "Models", "Add Synara attribution", "created with synara pull requests attribution", "Add Synara attribution to pull requests."),
        settings_entry!("models", "Models", "Git writing model", "provider account commit branch pull request", "Model used to write Git messages."),
        settings_entry!("models", "Models", "Saved model slugs", "custom models provider model slug add remove reset", "Add custom model slugs for supported providers."),
        settings_entry!("usage", "Usage", "Usage popovers", "usage summary provider composer model picker", "Show a usage summary when opening a provider or the composer model picker."),
        settings_entry!("usage", "Usage", "Show details by default", "usage details default popovers", "Show usage details by default in usage popovers."),
        settings_entry!("usage", "Usage", "Show banked resets", "banked resets usage quota", "Show banked resets in usage popovers."),
        settings_entry!("usage", "Usage", "Show credits and token totals", "credits token totals quota usage", "Show credits and token totals in usage popovers."),
        settings_entry!("usage", "Usage", "Sidebar usage rings", "sidebar weekly 5h quota usage", "Show both limits as two rings, or a single ring for one of them."),
        settings_entry!("usage", "Usage", "Rate limit warnings", "provider close to rate limit warning", "Warn when a provider reports that you are close to a rate limit."),
        settings_entry!("computer", "Computer use", "Live preview", "desktop control computer preview agent acts", "Show the live preview the first time an agent acts on the desktop."),
        settings_entry!("integrations", "External agents", "Connect a coding agent", "external MCP setup pairing permissions shared local checkout", "Create a connection for a coding agent."),
        settings_entry!("integrations", "External agents", "Connected agents", "external MCP revoke connections", "Review project access and expiry."),
        settings_entry!("appsnap", "AppSnap", "Enable AppSnap", "appsnap screen recording input monitoring permissions", "Capture the active window and attach it to the composer."),
        settings_entry!("appsnap", "AppSnap", "Shortcut", "appsnap capture shortcut option", "Choose a two-key shortcut."),
        settings_entry!("appsnap", "AppSnap", "Capture sound", "shutter sound appsnap capture", "Play a sound when an AppSnap is captured."),
        settings_entry!("worktrees", "Worktrees", "Fetch before creating worktrees", "latest upstream remote base branch", "Start new worktrees from the latest remote commit of their base branch."),
        settings_entry!("worktrees", "Worktrees", "Delete worktree on archive", "archive undo clean worktree delete task stopped", "Remove a clean worktree only if the task has stopped."),
        settings_entry!("archive", "Archive", "Archive completed threads", "automatically archive threads completed idle week", "Automatically archive threads when their task completes and they have been idle for a week."),
        settings_entry!("privacy", "Privacy", "Share error reports", "anonymous crash error reports diagnostics", "Send anonymized crash and error reports to help fix bugs."),
        settings_entry!("privacy", "Privacy", "Share usage statistics", "anonymous product usage statistics analytics", "Send anonymized product usage statistics."),
        settings_entry!("about", "About", "Version", "app build", "Current application version."),
        settings_entry!("about", "About", "Release history", "changelog updates what's new", "A running log of every update, newest first."),
        settings_entry!("advanced", "Advanced", "Ask before quitting", "running chats exit close preferences", "Show the quit question while chats are running. When this is off, quitting never asks."),
        settings_entry!("advanced", "Advanced", "Recovery tools", "repair local state recover rebuild project indexes snapshots", "Rebuild local project indexes without clearing existing chats when the local state gets out of sync."),
    ]
}

pub(super) fn settings_search_entry_target(entry: &SettingsSearchEntry) -> String {
    entry
        .target
        .map(str::to_string)
        .unwrap_or_else(|| setting_row_anchor_id(entry.title))
}

pub(super) fn settings_search_entry_is_visible(s: &ShellState, entry: &SettingsSearchEntry) -> bool {
    #[cfg(target_os = "macos")]
    if entry.title == "Notch island" {
        return s.island.supported();
    }
    if entry.title == "Keep computer awake" && !s.general.power_available {
        return false;
    }
    // Provider-scoped optional rows disappear with the provider upstream, so
    // search must not deep-link to a row that is not rendered.
    !(entry.section == "usage"
        && entry.title == "Show banked resets"
        && !provider_enabled(s, "codex"))
}

pub(super) fn ranked_settings_search_entries(query: &str) -> Vec<&'static SettingsSearchEntry> {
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

pub(super) fn select_settings_section(s: &mut ShellState, section: &str) {
    s.recovery.expanded = false;
    s.general.git_model_open = false;
    s.settings_section = section.to_string();
    s.settings_search_input = rune::TextEdit::default();
    #[cfg(target_os = "macos")]
    if matches!(section, "appsnap" | "computer") {
        crate::appsnap::check(s, crate::appsnap::Check::Refresh);
    }
    if section == "profile" {
        profile::refresh(s);
    } else if section == "worktrees" {
        worktrees::refresh(s);
    } else if section == "connectors" {
        connectors::refresh(s);
    } else if section == "skills" {
        skills::refresh(s);
    } else if section == "alto" {
        crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
    } else if s.settings_section == "usage" {
        s.analytics.active = false;
        usage::refresh(s);
    }
}

pub(super) fn open_settings_surface(s: &mut ShellState) {
    let already_open = s.surface == "settings";
    s.account_popover_open = false;
    s.surface = "settings".into();
    s.settings_section = "general".into();
    if !already_open {
        s.settings_search_input = rune::TextEdit::default();
    }
}

pub(super) fn is_settings_menu_accelerator(ev: &rune::KeyEvent) -> bool {
    ev.is_command(',') && !ev.mods.shift && !ev.mods.alt
}

pub(super) fn select_settings_search_result(s: &mut ShellState, tx: &mut rune::Tx, entry: &SettingsSearchEntry) {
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

fn custom_model_slug_font() -> rune::TextStyle {
    // `<code>` rows upstream use text-ui-lg: 13px × 1.08, rounded to 14px.
    rune::TextStyle::new(14.0, 400.0)
        .lh(21.0)
        .family(rune::Family::SystemMono)
}

pub(super) fn custom_model_key_fragment(value: &str) -> String {
    // Keep element keys readable while encoding every other UTF-8 byte
    // collision-free (`/` becomes `_2F`, a literal `_` becomes `_5F`).
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("_{byte:02X}"));
        }
    }
    out
}

fn custom_models_settings_row(s: &ShellState, k: &Kit) -> El {
    let providers = custom_model_editor_providers(s);
    let active_provider = providers
        .iter()
        .copied()
        .find(|provider| *provider == s.custom_model_provider)
        .or_else(|| providers.first().copied());
    let mut saved_rows = Vec::new();
    for provider in &providers {
        if let Some(models) = s.custom_models_by_provider.get(*provider) {
            for slug in models {
                saved_rows.push((*provider, slug.clone()));
            }
        }
    }

    let mut title = row().key("custom-models-title-row")
        .gap(4.0)
        .items_center()
        .child(text("Saved model slugs".to_string()).font(type_::body()).color(k.c.text_base));
    if !saved_rows.is_empty() {
        title = title.child(
            el().key("custom-models-reset")
                .role("button")
                .label("Reset custom models")
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .size(20.0, 20.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(rune::icon(&rune_theme_opencode::icons::RESET, 10.0).color(k.c.text_muted))
                .on_press(|s: &mut ShellState| reset_custom_models(s)),
        );
    }

    let mut content = col().key("custom-models-content")
        .w_full()
        .mt(16.0)
        .gap(8.0)
        .child(
            el().key("custom-models-top-divider")
                .w_full()
                .h(1.0)
                .mb(8.0)
                .fill(k.c.border_base),
        );

    if let Some(active) = active_provider {
        let active_string = active.to_string();
        let provider_label = provider_display_name(active);
        let trigger_fill = if s.custom_model_provider_menu_open { k.c.layer_02 } else { k.c.bg_base };
        let trigger = row().key("custom-model-provider-select")
            .role("button")
            .label("Custom model provider")
            .focusable(true)
            .press_on_return()
            .tab_always(true)
            .w(160.0)
            .h(28.0)
            .px(9.0)
            .gap(6.0)
            .radius(6.0)
            .items_center()
            .fill(trigger_fill)
            .border(1.0, k.c.border_base)
            .hover_fill(k.c.layer_02)
            .child(
                el().key("custom-model-provider-value-wrap")
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        text(provider_label.to_string())
                            .font(type_::body())
                            .color(k.c.text_base)
                            .truncate(),
                    ),
            )
            .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 16.0).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| {
                s.custom_model_provider_menu_open = !s.custom_model_provider_menu_open;
            });

        let empty_input = TextEdit::default();
        let input_state = s
            .custom_model_inputs
            .get(active)
            .unwrap_or(&empty_input);
        let edit_provider = active_string.clone();
        let change_provider = active_string.clone();
        let submit_provider = active_string.clone();
        let input = rune::text_input(input_state, type_::ui_sm())
            .key("custom-model-slug-input")
            .single_line()
            .label("Custom model slug")
            .placeholder(custom_model_example(active), k.c.text_faint)
            .grow(1.0)
            .color(k.c.text_base)
            .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
            .on_edit(move |s: &mut ShellState| custom_model_input_mut(s, &edit_provider))
            .on_input_change(move |s: &mut ShellState, _tx| {
                s.custom_model_errors.remove(&change_provider);
            })
            .on_submit(move |s: &mut ShellState, _tx| {
                add_custom_model(s, &submit_provider);
            });
        let input_shell = el().key("custom-model-input-shell")
            .grow(1.0)
            .min_w(0.0)
            .h(28.0)
            .px(10.0)
            .radius(8.0)
            .fill(k.c.layer_01)
            .border(
                1.0,
                if input_state.focused { k.c.border_focus } else { k.c.border_base },
            )
            .child(input);
        let add_provider = active_string.clone();
        let add_button = row().key("custom-model-add")
            .role("button")
            .label("Add custom model")
            .focusable(true)
            .press_on_return()
            .tab_always(true)
            .h(32.0)
            .px(11.0)
            .gap(8.0)
            .radius(8.0)
            .items_center()
            .fill(k.c.bg_base)
            .border(1.0, k.c.border_base)
            .hover_fill(k.c.layer_02)
            .child(rune::icon(&rune_theme_opencode::icons::PLUS, 14.0).color(k.c.text_base))
            .child(text("Add".to_string()).font(type_::label_medium()).color(k.c.text_base))
            .on_press(move |s: &mut ShellState| add_custom_model(s, &add_provider));

        content = content.child(
            row().key("custom-model-editor-row")
                .w_full()
                .gap(8.0)
                .items_center()
                .child(trigger)
                .child(input_shell)
                .child(add_button),
        );
    } else {
        content = content.child(
            text("Enable a provider in Settings → Providers to add custom models.".to_string())
                .font(type_::body())
                .color(k.c.text_muted),
        );
    }

    if let Some(active) = active_provider {
        if let Some(error) = s.custom_model_errors.get(active) {
            content = content.child(
                text(error.clone())
                    .key("custom-model-error")
                    .font(type_::body())
                    .color(crate::theme::c("#e5484d")),
            );
        }
    }

    if !saved_rows.is_empty() {
        let visible_count = if s.custom_models_show_all { saved_rows.len() } else { saved_rows.len().min(5) };
        let mut list = col().key("custom-models-list")
            .w_full()
            .mt(4.0)
            .radius(8.0)
            .border(1.0, k.c.border_base)
            .fill(k.c.layer_01);
        for (index, (provider, slug)) in saved_rows.iter().take(visible_count).enumerate() {
            let provider = *provider;
            let slug = slug.clone();
            let row_key = custom_model_key_fragment(&format!("{provider}-{slug}"));
            let remove_slug = slug.clone();
            if index > 0 {
                list = list.child(
                    el().key(format!("custom-model-divider-{row_key}"))
                        .w_full()
                        .h(1.0)
                        .fill(k.c.border_base),
                );
            }
            list = list.child(
                row().key(format!("custom-model-row-{row_key}"))
                    .w_full()
                    .px(16.0)
                    .py(8.0)
                    .gap(12.0)
                    .items_center()
                    .child(
                        el().key(format!("custom-model-provider-{row_key}"))
                            .w(88.0)
                            .child(
                                text(provider_display_name(provider).to_string())
                                    .font(type_::body())
                                    .color(k.c.text_muted)
                                    .truncate(),
                            ),
                    )
                    .child(
                        el().key(format!("custom-model-slug-{row_key}"))
                            .grow(1.0)
                            .min_w(0.0)
                            .child(
                                text(slug.clone())
                                    .font(custom_model_slug_font())
                                    .color(k.c.text_base)
                                    .truncate(),
                            ),
                    )
                    .child(
                        el().key(format!("custom-model-remove-{row_key}"))
                            .role("button")
                            .label(format!("Remove {slug}"))
                            .focusable(true)
                            .press_on_return()
                            .tab_always(true)
                            .size(22.0, 22.0)
                            .radius(6.0)
                            .center()
                            .hover_fill(k.c.layer_02)
                            .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 14.0).color(k.c.text_muted))
                            .on_press(move |s: &mut ShellState| {
                                remove_custom_model(s, provider, &remove_slug);
                            }),
                    ),
            );
        }
        content = content.child(list);
        let hidden = saved_rows.len().saturating_sub(visible_count);
        if hidden > 0 || (s.custom_models_show_all && saved_rows.len() > 5) {
            let label = if s.custom_models_show_all {
                "Show less".to_string()
            } else {
                format!("Show more ({hidden})")
            };
            content = content.child(
                el().key("custom-models-show-toggle")
                    .role("button")
                    .label(&label)
                    .focusable(true)
                    .press_on_return()
                    .tab_always(true)
                    .px(2.0)
                    .py(2.0)
                    .child(text(label).font(type_::body()).color(k.c.text_muted))
                    .on_press(|s: &mut ShellState| {
                        s.custom_models_show_all = !s.custom_models_show_all;
                    }),
            );
        }
    }

    col().key(setting_row_anchor_id("Saved model slugs"))
        .w_full()
        .py(6.0)
        .gap(4.0)
        .child(title)
        .child(
            text("Add custom model slugs for supported providers.".to_string())
                .w(480.0)
                .wrap()
                .font(type_::mono_caption())
                .color(k.c.text_muted),
        )
        .child(content)
        .into()
}

pub(super) fn settings_surface(s: &ShellState, k: &Kit) -> El {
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
    let settings_nav_bg = crate::theme::of(s.ui_dark_theme()).sidebar;
    let mut nav = col().key("settings-nav")
        .w(crate::SIDEBAR_WIDTH)
        .scroll(rune::ScrollSpec::default())
        .h_full()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .pl(7.0)
        .pr(6.0)
        .pt(6.0)
        .pb(12.0)
        .gap(2.0);
    if !translucent_sidebar_on(s) {
        nav = nav.fill(settings_nav_bg);
    }
    nav = nav
        .child(
            el().key("settings-title")
                .w_full()
                .px(10.0)
                .h(32.0)
                .items_center()
                .mb(9.0)
                .child(
                    text("Settings").font(crate::display_font(17.0).lh(25.5)).color(k.c.text_base),
                ),
        )
        .child(
            el().key("settings-search")
                .w(236.0)
                .ml(4.0)
                .min_h(28.0)
                .px(14.0)
                .py(5.0)
                .items_center()
                .radius(9999.0)
                .fill(k.c.text_base.alpha(0.03))
                .border(1.0, if s.settings_search_input.focused { k.c.border_focus } else { k.c.border_base })
                .child(
                    row().key("settings-search-row")
                        .w_full()
                        .gap(9.0)
                        .items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 14.0).color(k.c.text_faint))
                        .child(
                            rune::text_input(&s.settings_search_input, type_::ui_sm())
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
        .child(el().key("settings-nav-gap").h(7.0));
    let settings_query = s.settings_search_input.text.trim();
    let settings_results = ranked_settings_search_entries(settings_query)
        .into_iter()
        .filter(|entry| settings_search_entry_is_visible(s, entry))
        .collect::<Vec<_>>();
    if !settings_query.is_empty() {
        if settings_results.is_empty() {
            nav = nav.child(
                text("No matching settings".to_string())
                    .font(type_::ui_xs())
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
                            .child(text(entry.section_label.to_string()).font(type_::body()).color(k.c.text_muted))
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
                            .child(text(entry.title.to_string()).font(type_::body()).color(k.c.text_base).truncate())
                            .on_press_tx(select_section_title),
                    ),
            );
        }
    } else {
        for (group_label, items) in groups {
            if !group_label.is_empty() {
                nav = nav
                    .child(el().key(format!("sg-{group_label}-gap")).h(11.0))
                    .child(
                        el().key(format!("sg-{group_label}-title")).pl(8.0).pt(1.5).mb(1.5)
                            .child(text(group_label.to_string()).font(type_::body()).color(k.c.text_muted)),
                    );
            }
            for (id, label, _desc, icon, beta) in *items {
                if *id == "alto" && !s.billing_available && s.settings_section != "alto" {
                    continue;
                }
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
                            .pl(2.0)
                            .w_full()
                            .gap(8.0 * density_scale)
                            .items_center()
                            .child(rune::icon(*icon, 14.0).color(k.c.text_base))
                            .child(
                                text(label.to_string())
                                    .font(type_::body())
                                    .color(k.c.text_base),
                            )
                            .child(el().key(format!("settings-navsp-{id}")).grow(1.0))
                            .child(if *beta {
                                el().key(format!("settings-beta-{id}"))
                                    .px(6.0)
                                    .radius(8.0)
                                    .border(1.0, k.c.border_base)
                                    .fill(k.c.layer_01)
                                    .child(text("Beta".to_string()).font(type_::ui_xs()).color(k.c.text_muted))
                            } else {
                                el().key(format!("settings-beta-none-{id}"))
                            }),
                    );
                if active {
                    rowel = rowel.fill(k.c.text_base.alpha(0.03));
                }
                nav = nav.child(rowel.on_press(move |s: &mut ShellState| {
                    select_settings_section(s, &idstr);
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
        wrap_vibrant_sidebar("settings-nav-vibrant", crate::SIDEBAR_WIDTH, s.ui_dark_theme(), [0.0; 4], nav)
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
                .child(if s.sidebar_hidden {
                    el().key("settings-nav-hidden").w(0.0)
                } else {
                    nav
                })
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
                                .w_full()
                                .max_w(672.0)
                                .px(24.0)
                                .pt(32.0)
                                .pb(24.0)
                                .gap(6.0)
                                .child(
                                    row().key("settings-title-row")
                                        .w_full()
                                        .items_center()
                                        .child(
                                            text(title.to_string())
                                                .font(rune::TextStyle::new(20.0, 500.0).lh(28.0).tracking(-0.5))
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
                                                        .child(text(header_action_label.to_string()).font(type_::ui_xs()).color(k.c.text_base)),
                                                )
                                                .into()
                                        }),
                                )
                                .child(
                                    text(desc.to_string())
                                        .font(type_::body().lh(s.chat_font_size_px as f32 * 1.625))
                                        .color(k.c.text_muted),
                                )
                                .child(el().key("settings-gap").h(19.5))
                                .child(if s.settings_section == "alto" {
                                    settings_alto_body(s, k)
                                } else if s.settings_section == "archive" {
                                    settings_archive_panel(s, k)
                                } else {
                                    settings_body(s, k)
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
                .font(type_::body())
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
                    .child(text("No archived threads".to_string()).font(type_::body()).color(k.c.text_base))
                    .child(text("Archived threads will appear here and can be restored to the sidebar.".to_string()).font(type_::mono_caption()).color(k.c.text_muted).w(360.0).wrap()),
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
                rune::text_input(&s.archive_search_input, type_::body())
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
            .child(text(count_label).font(type_::mono_caption()).color(k.c.text_muted))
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
                        .font(type_::body())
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
                            .child(text(t.title.clone()).font(type_::body()).color(k.c.text_base).truncate())
                            .child(
                                text(format!("Archived {}", crate::commands::relative_time_pub(stamp)))
                                    .font(type_::mono_caption())
                                    .color(k.c.text_muted),
                            ),
                    )
                    .child(
                        archive_button(format!("archive-restore-{}", t.id), "Restore".into(), false, k)
                            .on_press_tx(move |_s: &mut ShellState, tx: &mut rune::Tx| {
                                crate::commands::begin_archive_undo(&tid_restore, tx.clock());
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

pub(super) fn set_card(key: &str, k: &Kit, density_scale: f32, children: Vec<El>) -> El {
    // Electron SETTINGS_CARD_CLASS_NAME + SETTINGS_STACKED_ROWS_DIVIDER_CLASS_NAME:
    // rounded-xl (12px), 1px border, soft fill, and 1px hairline dividers between rows.
    // General uses 20px minimum title rows. Account for Rune's half-pixel
    // inset on each edge of a stacked row, including the shared separator.
    let row_padding = 10.0 * density_scale + if key.starts_with("sb-gen-") { 0.5 } else { 0.0 };
    let mut c = col().key(key.to_string())
        .w_full()
        .mb(20.0)
        .radius(12.0)
        .fill(if k.c.bg_base == crate::theme::dark().background { crate::theme::c("#161616") } else { k.c.layer_01 })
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
                .px(13.0)
                .py(row_padding)
                .child(ch),
        );
    }
    c.into()
}

fn set_subhead(label: &str, k: &Kit) -> El {
    el().key(format!("ssub-{label}"))
        .px(8.0)
        .py(4.0)
        .mb(4.0)
        .child(text(label.to_string()).font(type_::body()).color(k.c.text_muted))
}

fn usage_account(s: &ShellState, account: &state::ProviderAccountOption, k: &Kit) -> El {
    let key = account.instance_id.clone();
    let label = usage::label(s, account);
    let icon_key = usage::icon_name(&account.provider);
    let selected = usage::selected(s);
    let on = selected.iter().any(|a| a.instance_id == key);
    let mut r = row().key(format!("usage-{key}"))
        .w_full()
        .py(5.0)
        .gap(8.0)
        .items_center();
    if let Some(ic) = crate::provider_icons::named(icon_key) {
        r = r.child(rune::icon(ic, 13.0).color(k.c.text_muted));
    }
    r.child(
            el().key(format!("sts-{key}-l")).grow(1.0).child(
                text(label.to_string()).font(type_::body()).color(k.c.text_base),
            ),
        )
        .child(
            rune_kit::Switch::new(on).label(format!("Show usage for {label}")).hide_label()
                .on_toggle(move |s: &mut ShellState| {
                    usage::toggle(s, &key);
                })
                .build(k).disabled(!on && selected.len() >= usage::MAX_ACCOUNTS),
        )
        .into()
}

fn effort_display_mode(toggles: &std::collections::HashMap<String, bool>) -> usize {
    let bars = toggles.get("chats-effort-bars").copied().unwrap_or(true);
    let label = toggles.get("chats-effort-label").copied().unwrap_or(true);
    if !bars {
        2
    } else if label {
        0
    } else {
        1
    }
}

fn set_effort_display_mode(s: &mut ShellState, mode: usize) {
    s.settings_toggles
        .insert("chats-effort-bars".to_string(), mode != 2);
    s.settings_toggles
        .insert("chats-effort-label".to_string(), mode != 1);
    save_settings_toggles(&s.settings_toggles);
}

fn set_effort_display_row(k: &Kit, toggles: &std::collections::HashMap<String, bool>) -> El {
    let label = "Effort in the composer";
    let caption = "Show reasoning effort next to the model as bars, its name, or both. Scroll over the bars or click one to change it.";
    let selected = effort_display_mode(toggles);
    let changed = toggles.get("chats-effort-bars").copied().unwrap_or(true) != true
        || toggles.get("chats-effort-label").copied().unwrap_or(true) != true;
    let reset_base = el().key("effort-display-reset").size(20.0, 20.0);
    let reset = if changed {
        reset_base
            .role("button")
            .label("Reset Effort in the composer to default")
            .radius(6.0)
            .center()
            .hover_fill(k.c.layer_02)
            .child(rune::icon(&rune_theme_opencode::icons::RESET, 12.0).color(k.c.text_muted))
            .on_press(|s: &mut ShellState| set_effort_display_mode(s, 0))
    } else {
        reset_base
    };

    let mut segmented = row().key("effort-display-segmented")
        .role("radiogroup")
        .label("Effort in the composer")
        .gap(4.0)
        .items_center();
    for (index, option) in ["Both", "Bars", "Name"].iter().enumerate() {
        let active = index == selected;
        segmented = segmented.child(
            el().key(format!("effort-display-{}", option.to_lowercase()))
                .role("radio")
                .label(option.to_string())
                .checked(active)
                .focusable(true)
                .focus_on_press()
                .press_on_return()
                .tab_index(if active { 0 } else { -1 })
                .focus_ring(2.0, if active { 1.0 } else { 0.0 }, k.c.border_focus)
                .h(28.0)
                .px(10.0)
                .radius(8.0)
                .center()
                .fill(if active { k.c.layer_02 } else { rune::Color::TRANSPARENT })
                .hover_fill(k.c.layer_02)
                .child(
                    text(option.to_string())
                        .font(type_::body())
                        .color(if active { k.c.text_base } else { k.c.text_muted }),
                )
                .on_key(move |s: &mut ShellState, ev: &rune::KeyEvent, tx: &mut rune::Tx| {
                    let delta = match ev.key {
                        rune::Key::Right | rune::Key::Down => 1isize,
                        rune::Key::Left | rune::Key::Up => -1isize,
                        _ => return false,
                    };
                    const OPTION_KEYS: [&str; 3] = [
                        "effort-display-both",
                        "effort-display-bars",
                        "effort-display-name",
                    ];
                    let next = (index as isize + delta).rem_euclid(OPTION_KEYS.len() as isize) as usize;
                    if next != index {
                        set_effort_display_mode(s, next);
                    }
                    tx.focus(OPTION_KEYS[next], true);
                    true
                })
                .on_press(move |s: &mut ShellState| set_effort_display_mode(s, index)),
        );
    }

    let left = col().key("effort-display-left")
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(
            row().key("effort-display-title-row")
                .gap(6.0)
                .items_center()
                .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
                .child(reset),
        )
        .child(text(caption.to_string()).w(430.0).wrap().font(type_::mono_caption()).color(k.c.text_muted));

    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(16.0)
        .items_center()
        .child(left)
        .child(segmented)
        .into()
}

fn set_tog(key: &'static str, label: &str, caption: &str, k: &Kit, toggles: &std::collections::HashMap<String, bool>) -> El {
    let on = toggles.get(key).copied().unwrap_or(false);
    let reset: Option<fn(&mut ShellState)> = match (key, on) {
        ("wt-fetch", false) => Some(|s| toggle_setting_key(s, "wt-fetch")),
        ("wt-delete-on-archive", true) => Some(|s| toggle_setting_key(s, "wt-delete-on-archive")),
        _ => None,
    };
    col().key(setting_row_anchor_id(label))
        .w_full()
        .py(6.0)
        .gap(4.0)
        .child(
            row().key(format!("st-{key}-row"))
                .w_full()
                .items_center()
                .child(el().key(format!("st-{key}-l")).grow(1.0).child(
                    if key.starts_with("wt-") {
                        setting_title(label, reset, k)
                    } else {
                        text(label.to_string()).font(type_::body()).color(k.c.text_base).into()
                    },
                ))
                .child(
                    rune_kit::Switch::new(on).label(label).hide_label()
                        .on_toggle(move |s: &mut ShellState| {
                            toggle_setting_key(s, key);
                        })
                        .build(k),
                ),
        )
        .child(text(caption.to_string()).w(480.0).wrap().font(type_::mono_caption()).color(k.c.text_muted))
        .into()
}

pub(super) fn display_fs_path(path: &str) -> String {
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
                .child(text("Keybindings".to_string()).font(type_::body()).color(k.c.text_base))
                .child(
                    text("Open the persisted `keybindings.json` file to edit advanced bindings directly.".to_string())
                        .w(420.0)
                        .wrap()
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                )
                .child(
                    text(path_label)
                        .w(420.0)
                        .wrap()
                        .font(type_::mono_caption())
                        .color(k.c.text_base),
                )
                .child(
                    text(status)
                        .w(420.0)
                        .wrap()
                        .font(type_::mono_caption())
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
                .child(text(control_label.to_string()).font(type_::body()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.keybindings_file_opening = true;
                    s.keybindings_file_error.clear();
                    crate::commands::send(crate::commands::ShellCommand::OpenKeybindingsFile(target.clone()));
                }),
        )
        .into()
}

pub(super) fn custom_model_editor_providers(s: &ShellState) -> Vec<&'static str> {
    // Upstream `MODEL_PROVIDER_SETTINGS` insertion order, minus Droid. Command
    // Code is a Rune-only provider extension and stays next to the other local CLI agents.
    const EDITOR_ORDER: [&str; 10] = [
        "codex",
        "claudeAgent",
        "cursor",
        "devin",
        "antigravity",
        "grok",
        "opencode",
        "pi",
        "commandcode",
        "omp",
    ];
    EDITOR_ORDER
        .iter()
        .copied()
        .filter(|provider| !s.disabled_providers.iter().any(|disabled| disabled == provider))
        .collect()
}

fn custom_model_example(provider: &str) -> &'static str {
    match provider {
        "codex" => "gpt-6.7-codex-ultra-preview",
        "claudeAgent" => "claude-custom-model",
        "cursor" => "composer-2",
        "devin" => "adaptive",
        "antigravity" => "Gemini 4 Pro",
        "grok" => "grok-4.6",
        "opencode" => "openai/gpt-5",
        "pi" => "anthropic/claude-sonnet-4-5",
        "omp" => "anthropic/claude-sonnet-4-5",
        "commandcode" => "command-code-model",
        _ => "provider/model",
    }
}

pub(super) fn validate_custom_model_input(
    s: &ShellState,
    provider: &str,
    value: &str,
) -> Result<String, String> {
    let normalized = crate::model_metadata::normalize_model_slug(value, provider);
    if normalized.is_empty() {
        return Err("Enter a model slug.".to_string());
    }
    if crate::model_metadata::is_built_in_model_slug(provider, &normalized) {
        return Err("That model is already built in.".to_string());
    }
    if crate::model_metadata::model_slug_length(&normalized) > crate::bridge::MAX_CUSTOM_MODEL_LENGTH {
        return Err(format!(
            "Model slugs must be {} characters or less.",
            crate::bridge::MAX_CUSTOM_MODEL_LENGTH
        ));
    }
    if s.custom_models_by_provider
        .get(provider)
        .is_some_and(|models| models.iter().any(|model| model == &normalized))
    {
        return Err("That custom model is already saved.".to_string());
    }
    Ok(normalized)
}

pub(super) fn custom_model_input_mut<'a>(s: &'a mut ShellState, provider: &str) -> &'a mut TextEdit {
    s.custom_model_inputs
        .entry(provider.to_string())
        .or_insert_with(TextEdit::default)
}

fn push_custom_model_update(s: &mut ShellState, provider: &str, models: Vec<String>) {
    let rollback = s
        .custom_models_by_provider
        .get(provider)
        .cloned()
        .unwrap_or_default();
    s.custom_models_by_provider
        .insert(provider.to_string(), models.clone());
    crate::commands::send(crate::commands::ShellCommand::UpdateCustomModels(vec![
        (provider.to_string(), models, rollback),
    ]));
}

pub(super) fn add_custom_model(s: &mut ShellState, provider: &str) {
    let value = custom_model_input_mut(s, provider).text.clone();
    match validate_custom_model_input(s, provider, &value) {
        Ok(model) => {
            let mut models = s
                .custom_models_by_provider
                .get(provider)
                .cloned()
                .unwrap_or_default();
            models.push(model);
            push_custom_model_update(s, provider, models);
            custom_model_input_mut(s, provider).amend_text(String::new());
            s.custom_model_errors.remove(provider);
        }
        Err(error) => {
            s.custom_model_errors.insert(provider.to_string(), error);
        }
    }
}

pub(super) fn remove_custom_model(s: &mut ShellState, provider: &str, slug: &str) {
    let mut models = s
        .custom_models_by_provider
        .get(provider)
        .cloned()
        .unwrap_or_default();
    models.retain(|model| model != slug);
    push_custom_model_update(s, provider, models);
    s.custom_model_errors.remove(provider);
}

fn reset_custom_models(s: &mut ShellState) {
    let updates = custom_model_editor_providers(s)
        .into_iter()
        .map(|provider| {
            let rollback = s
                .custom_models_by_provider
                .get(provider)
                .cloned()
                .unwrap_or_default();
            s.custom_models_by_provider
                .insert(provider.to_string(), Vec::new());
            (provider.to_string(), Vec::new(), rollback)
        })
        .collect::<Vec<_>>();
    if updates.is_empty() {
        return;
    }
    s.custom_model_errors.clear();
    s.custom_models_show_all = false;
    crate::commands::send(crate::commands::ShellCommand::UpdateCustomModels(updates));
}

fn default_new_chat_account_row(s: &ShellState, k: &Kit) -> El {
    let label = "Agent and account";
    let caption = "New chats start on this account until you pick another in the model picker. After that they reuse your most recent choice.";
    let options = new_chat_account_options(s);
    let selected = selected_new_chat_account(s);
    let dirty = s.default_provider != DEFAULT_NEW_CHAT_PROVIDER
        || !s.default_provider_instance_id.is_empty();
    let title = setting_title(label, dirty.then_some(|s| {
        reset_default_new_chat_account(s);
        s.default_account_menu_open = false;
    }), k);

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
        .h(32.0)
        .px(12.0)
        .gap(8.0)
        .radius(8.0)
        .items_center()
        .fill(k.c.layer_01)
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
                        .font(type_::body())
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
        .gap(10.0)
        .items_center()
        .child(
            col().key("default-account-left")
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(title)
                .child(text(caption.to_string()).w_full().wrap().font(type_::body()).color(k.c.text_muted)),
        )
        .child(trigger)
        .into()
}

fn git_model_row(s: &ShellState, k: &Kit) -> El {
    let selected = &s.general.git_model;
    let name = s.models.iter()
        .find(|model| model.provider == selected.provider && model.slug == selected.slug)
        .map(|model| model.name.as_str())
        .unwrap_or(&selected.slug);
    let label = s.provider_account_options.iter()
        .find(|account| account.instance_id == selected.instance_id &&
            account.label != provider_display_name(&selected.provider))
        .map(|account| format!("{} / {name}", account.label))
        .unwrap_or_else(|| name.to_owned());
    select_row("Git writing model", "Used for generated commit messages, PR titles, and branch names.",
        &label, None, s.general.git_model_changed(), k)
}

pub(super) fn git_model_menu(s: &ShellState, k: &Kit) -> El {
    let mut panel = motion::popover_motion(
        col().key("git-model-menu").w(280.).max_h(320.)
            .scroll(rune::ScrollSpec::default()).px(4.).py(4.)
            .radius(10.).fill(k.c.layer_01).border(1., k.c.border_base),
    );
    let mut empty = true;
    for (label, model) in crate::accounts::account_models(s) {
        if !matches!(model.provider.as_str(), "codex" | "claudeAgent" | "cursor" | "droid" | "opencode") {
            continue;
        }
        empty = false;
        let label = label.replacen(" · ", " / ", 1);
        panel = panel.child(
            row().key(format!("git-model-{}-{}", model.instance_id, model.slug))
                .role("button").label(label.clone()).focusable(true)
                .press_on_return().tab_always(true)
                .w_full().px(8.).py(5.).radius(6.).hover_fill(k.c.layer_02)
                .child(text(label).font(type_::body()).color(k.c.text_base).truncate())
                .on_press(move |s: &mut ShellState| general::select_git_model(s, &model)),
        );
    }
    if empty {
        panel = panel.child(settings_caption("No available models", k));
    }
    let menu = rune_kit::popover::anchored(k, panel, "src-Git writing model-c", rune_kit::Placement::BottomEnd, 4.);
    el().key("git-model-layer")
        .pin(Some(0.), Some(0.), Some(0.), Some(0.))
        .on_press(|s: &mut ShellState| s.general.git_model_open = false)
        .child(menu)
}

fn writing_style_row(s: &ShellState, k: &Kit) -> El {
    let menu = Menu::WritingStyle;
    let (style, label) = menu.current(s);
    let caption = match style {
        "conventional" => "Use Conventional Commit prefixes and keep change request text concise.",
        "custom" => "Use your instructions for change descriptions and change requests.",
        _ => "In each project, matches recent change descriptions and change request titles.",
    };
    let selection = select_row(menu.title(), caption, label, Some(menu), s.general.writing_changed(), k);
    if style != "custom" {
        return selection;
    }
    let input = rune::text_input(&s.general.instructions, type_::body())
        .key("git-instructions")
        .label("Custom source control writing instructions")
        .input_budget(rune::InputBudget::utf16_user(4096))
        .w_full()
        .placeholder("Keep titles concise. Use short bullet points in descriptions.", k.c.text_muted)
        .on_edit(|s: &mut ShellState| &mut s.general.instructions)
        .on_input_change(|s: &mut ShellState, tx| {
            s.general.instructions_due = Some(tx.clock() + 0.2);
            tx.wake_after(std::time::Duration::from_millis(200));
        });
    col().w_full().gap(12.).child(selection).child(
        el().w_full().radius(8.).px(10.).py(8.).border(1., k.c.border_base)
            .child(rune::auto_grow(input, 5, 10)),
    )
}

fn general_select(menu: Menu, caption: &str, s: &ShellState, k: &Kit) -> El {
    let (value, label) = menu.current(s);
    select_row(menu.title(), caption, label, Some(menu), value != menu.default_key(), k)
}

fn setting_title(label: &str, reset: Option<fn(&mut ShellState)>, k: &Kit) -> El {
    let mut title = row().key(format!("setting-title-{label}"))
        .min_h(20.0)
        .gap(4.0)
        .items_center()
        .child(text(label.to_string()).font(type_::label_medium()).color(k.c.text_base));
    if let Some(reset) = reset {
        title = title.child(
            el().key(format!("setting-reset-{label}"))
                .role("button")
                .label(format!("Reset {label} to default"))
                .focusable(true)
                .press_on_return()
                .size(20.0, 20.0)
                .radius(6.0)
                .center()
                .hover_fill(k.c.layer_02)
                .child(rune::icon(&rune_theme_opencode::icons::RESET, 10.0).color(k.c.text_muted))
                .on_press(reset),
        );
    }
    title
}

fn select_row(label: &str, caption: &str, control: &str, menu: Option<Menu>, dirty: bool, k: &Kit) -> El {
    // Electron SettingsRow + SettingsSelectControl / Button outline:
    // h-8 px-3 rounded-lg border-border bg-background.
    let mut trigger = row().key(format!("src-{label}-c"))
        .w(if label == "Time format" { 160.0 } else { 176.0 })
        .h(32.0)
        .px(12.0)
        .radius(8.0)
        .items_center()
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .hover_fill(k.c.layer_02)
        .child(text(control.to_string()).font(type_::body()).color(k.c.text_base).truncate())
        .child(el().key(format!("src-{label}-spacer")).grow(1.0))
        .child(rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0).color(k.c.text_muted));
    let mut reset: Option<fn(&mut ShellState)> = None;
    if let Some(menu) = menu {
        trigger = trigger.role("button")
            .label(match menu {
                Menu::Threads => "Default thread mode",
                Menu::Time => "Timestamp format",
                _ => menu.title(),
            })
            .focusable(true)
            .press_on_return()
            .tab_always(true)
            .on_press(move |s: &mut ShellState| s.general.menu = Some(menu));
        if dirty {
            reset = Some(match menu {
                Menu::WritingStyle => |s| s.general.reset_writing(),
                Menu::Threads => |s| Menu::Threads.select(s, "local"),
                Menu::Time => |s| Menu::Time.select(s, "locale"),
                Menu::TitleWords => |s| Menu::TitleWords.select(s, "6"),
                Menu::ProjectOrder | Menu::SidebarOrder => |s| Menu::ProjectOrder.select(s, "manual"),
                Menu::ThreadOrder => |s| Menu::ThreadOrder.select(s, "updated_at"),
            });
        }
    } else {
        trigger = trigger.role("button").label("Git text generation model")
            .focusable(true).press_on_return().tab_always(true)
            .on_press(|s: &mut ShellState| s.general.git_model_open = true);
        if dirty {
            reset = Some(general::reset_git_model);
        }
    }
    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(10.0)
        .items_center()
        .child(
            col().key(format!("src-{label}-l"))
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .pb(if menu == Some(Menu::Time) { 1.0 } else { 0.0 })
                .child(setting_title(label, reset, k))
                .child(text(caption.to_string()).w_full().wrap().font(type_::body()).color(k.c.text_muted)),
        )
        .child(trigger)
        .into()
}

fn set_row_action(label: &str, caption: &str, control: &str, k: &Kit, action: impl Fn(&mut ShellState) + 'static) -> El {
    action_row(label, caption, control, k, false, action)
}

fn action_row(label: &str, caption: &str, control: &str, k: &Kit, disabled: bool, action: impl Fn(&mut ShellState) + 'static) -> El {
    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(10.0)
        .items_center()
        .child(
            col().key(format!("src-{label}-l"))
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(setting_title(label, None, k))
                .child(text(caption.to_string()).w_full().wrap().font(type_::body()).color(k.c.text_muted)),
        )
        .child(
            row().key(format!("src-{label}-c"))
                .role("button")
                .label(control)
                .disabled(disabled)
                .opacity(if disabled { 0.5 } else { 1.0 })
                .h(32.0)
                .px(12.0)
                .radius(8.0)
                .items_center()
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .child(text(control.to_string()).font(type_::body()).color(k.c.text_base))
                .on_press(action),
        )
        .into()
}

#[derive(Clone, Copy)]
enum Segment {
    Power,
    FollowUp,
    SidechatExpiry,
    VoiceEnter,
    UsageWindow,
    Metric,
    Period,
    Scope,
}

impl Segment {
    fn select(self, s: &mut ShellState, index: usize) {
        match self {
            Self::Power => general::set_power(index),
            Self::Metric => s.analytics.cost = Some(index == 0),
            Self::Period => {
                s.analytics.range = index;
                analytics::refresh(s);
            }
            Self::Scope => {
                s.analytics.device = index == 1;
                analytics::refresh(s);
            }
            Self::VoiceEnter => {
                s.general.voice_enter = if index == 1 { "send" } else { "stop" };
                save_appearance_settings(s);
            }
            Self::UsageWindow => {
                s.rail_usage.window = usage::WINDOWS[index];
                save_appearance_settings(s);
            }
            Self::FollowUp => {
                s.general.follow_up = if index == 1 { "steer" } else { "queue" };
                save_appearance_settings(s);
            }
            Self::SidechatExpiry => crate::commands::send(crate::commands::ShellCommand::UpdateGeneral(
                serde_json::json!({"sidechatExpiry": general::SIDECHAT_EXPIRY[index]}),
            )),
        }
    }
}

fn segmented_setting(
    label: &str,
    caption: &str,
    status: Option<&str>,
    options: &[&str],
    active: usize,
    setting: Option<Segment>,
    k: &Kit,
) -> El {
    // Electron SettingsSegmentedControl (SettingControls.tsx):
    // inline-flex items-center gap-1 of borderless size="sm" (h-7 px-2.5 rounded-lg)
    // buttons — active is variant="secondary" filled pill, inactive is variant="ghost".
    let mut seg = row().key(format!("srs-{label}-c")).gap(4.0).items_center();
    for (i, opt) in options.iter().enumerate() {
        let on = i == active;
        let button = el().key(format!("srs-{label}-{opt}"))
                .h(28.0)
                .px(10.0)
                .radius(8.0)
                .center()
                .fill(if on { k.c.layer_02 } else { rune::Color::TRANSPARENT })
                .hover_fill(k.c.layer_02)
                .child(
                    text(opt.to_string())
                        .font(type_::body())
                        .color(if on { k.c.text_base } else { k.c.text_muted }),
                );
        let button = if let Some(setting) = setting {
            button.role("button")
                .label(format!("{label}: {opt}"))
                .description(if on { "Selected" } else { "" })
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .on_press(move |s: &mut ShellState| setting.select(s, i))
        } else {
            button
        };
        seg = seg.child(button);
    }
    let reset: Option<fn(&mut ShellState)> = match setting {
        Some(Segment::Power) if active != 2 => Some(|s| Segment::Power.select(s, 2)),
        Some(Segment::VoiceEnter) if active != 0 => Some(|s| Segment::VoiceEnter.select(s, 0)),
        Some(Segment::UsageWindow) if active != 0 => Some(|s| Segment::UsageWindow.select(s, 0)),
        Some(Segment::FollowUp) if active != 0 => Some(|s| Segment::FollowUp.select(s, 0)),
        Some(Segment::SidechatExpiry) if active != 0 => Some(|s| Segment::SidechatExpiry.select(s, 0)),
        _ => None,
    };
    let mut left = col().key(format!("srs-{label}-l"))
        .grow(1.0)
        .min_w(0.0)
        .gap(2.0)
        .child(setting_title(label, reset, k))
        .child(text(caption.to_string()).w_full().wrap().font(type_::body()).color(k.c.text_muted));
    if let Some(st) = status {
        left = left.child(
            el().key(format!("srs-{label}-status")).pt(2.0).child(
                text(st.to_string()).font(type_::ui_sm().lh(21.0)).color(k.c.text_muted),
            ),
        );
    }
    row().key(setting_row_anchor_id(label))
        .w_full()
        .gap(10.0)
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
            .font(type_::body())
            .color(k.c.text_base)
            .into(),
    };
    row().key(format!("conn-item-{idx}"))
        .role("button")
        .label(format!("Connect {name}"))
        .focusable(true)
        .press_on_return()
        .on_press(move |s: &mut ShellState| connectors::choose(s, idx))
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
                        .font(type_::body())
                        .color(k.c.text_base),
                )
                .child(
                    text(desc.to_string())
                        .font(type_::mono_caption())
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


fn permission_rows(s: &ShellState, k: &Kit) -> Vec<El> {
    #[cfg(target_os = "macos")]
    if s.island.supported() {
        use crate::appsnap::{self, Check};
        let mut permissions = Vec::new();
        for (key, title, grant) in [
            ("screenRecording", "Screen Recording", "Grant Screen Recording"),
            ("inputMonitoring", "Input Monitoring", "Grant Input Monitoring"),
            ("accessibility", "Accessibility", "Grant Accessibility"),
        ] {
            if key == "accessibility" && s.settings_section != "computer" { continue; }
            let status = s.appsnap.permission(key);
            permissions.push(if status == "Permission required" {
                set_row_action(title, status, grant, k, move |s| appsnap::check(s, Check::Grant(key)))
            } else {
                settings_row(title, status, k)
            });
        }
        permissions.push(set_row_action("Recheck permissions", "", "Recheck", k, |s| appsnap::check(s, Check::Refresh)));
        return permissions;
    }
    let _ = s;
    vec![settings_caption("Desktop permissions require the Synara desktop app on macOS.", k)]
}

fn settings_body(s: &ShellState, k: &Kit) -> El {
    let section = s.settings_section.as_str();
    let toggles = &s.settings_toggles;
    let s_dark_theme = s.ui_dark_theme();
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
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
                text(label.to_string()).font(type_::mono_caption()).color(k.c.text_muted).into()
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
                                "fontsize" => s.chat_font_size_px = crate::type_scale::DEFAULT_SIZE,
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
                    .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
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
                            .child(text(o.to_string()).font(type_::body()).color(if active { k.c.text_accent } else { k.c.text_muted }))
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
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::mono_caption()).color(k.c.text_muted))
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
                                text(label.to_string()).font(type_::body()).color(k.c.text_base),
                            ))
                            .child(
                                rune_kit::Switch::new(on).label(label).hide_label()
                                    .on_toggle_tx(move |s: &mut ShellState, tx| {
                                        toggle_setting_key(s, &kk);
                                        if kk == "system-ui-font" {
                                            s.applied_font_slot = None;
                                        } else if kk == "font-smoothing" {
                                            tx.set_font_smoothing(crate::preferences::font_smoothing(s));
                                        }
                                    })
                                    .build(k),
                            ),
                    )
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::mono_caption()).color(k.c.text_muted))
                    .into()
            };
            let intensity_slider = |key: &str, label: &str, caption: &str| -> El {
                let enabled = s.appearance_bg_style != 2;
                let value = s.appearance_bg_intensity;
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
                                            .font(type_::mono_caption())
                                            .color(if enabled { k.c.text_muted } else { k.c.text_faint }),
                                    ),
                            ),
                    )
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::mono_caption()).color(k.c.text_muted))
                    .into()
            };
            let typography_row = |key: &str, label: &str, caption: &str, control: El, modified: bool, group: &str| -> El {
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
                    .child(text(caption.to_string()).w(480.0).wrap().font(type_::mono_caption()).color(k.c.text_muted))
                    .into()
            };
            let font_step = |step: i32, label: &'static str, glyph: &'static str| {
                let next = crate::type_scale::normalize_size(i32::from(s.chat_font_size_px) + step);
                el().key(format!("font-step-{step}"))
                    .role("button")
                    .label(label)
                    .disabled(next == s.chat_font_size_px)
                    .size(28.0, 28.0)
                    .radius(6.0)
                    .hover_fill(k.c.layer_02)
                    .center()
                    .child(text(glyph).font(type_::body()).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| {
                        s.chat_font_size_px = next;
                        save_appearance_settings(s);
                    })
            };
            let font_size_control = row().key("base-font-size-control")
                .gap(6.0)
                .items_center()
                .child(font_step(-1, "Decrease base font size", "−"))
                .child(text(format!("{} px", s.chat_font_size_px)).font(type_::body()).color(k.c.text_base))
                .child(font_step(1, "Increase base font size", "+"));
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
                            rune::text_input(&s.terminal_font_size_input, type_::body())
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
                .child(text("px".to_string()).font(type_::body()).color(k.c.text_muted));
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
                                .font(type_::mono_caption())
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
                            .child(text(suggestion.to_string()).font(type_::body()).color(k.c.text_base))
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
                            rune::text_input(&s.terminal_font_family_input, type_::body())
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
            let mode_lc = s.theme_mode.to_ascii_lowercase();
            let active_slot = if s_dark_theme { "Dark theme" } else { "Light theme" };
            let sep_color = if s_dark_theme { crate::theme::c("#222222") } else { k.c.border_base };
            let panel_bg = if s_dark_theme { crate::theme::c("#161616") } else { crate::theme::c("#ffffff") };
            let preview_bg = if s_dark_theme { crate::theme::c("#111111") } else { crate::theme::c("#f6f7f8") };
            let accent_hex = if s_dark_theme { "#F2612D" } else { "#C74614" };
            let bg_hex = if s_dark_theme { "#111111" } else { "#FFFFFF" };
            let fg_hex = if s_dark_theme { "#FCFCFC" } else { "#0D0D0D" };
            col().key("sb-appearance")
                .gap(6.0)
                .child(
                    row().key("sr-theme-head")
                        .w_full().px(8.0).pt(4.0).pb(5.0)
                        .items_center()
                        .child(el().key("sr-th-l").grow(1.0).child(
                            text("Theme".to_string()).font(type_::body()).color(k.c.text_muted),
                        )),
                )
                .child(
                    row().key(setting_row_anchor_id("Theme"))
                        .w_full()
                        .pb(6.0)
                        .child(
                            row().key("sr-theme-choices")
                                .w_full()
                                .ml(0.5)
                                .gap(12.0)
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
                                .px(17.0)
                                .pt(15.0)
                                .pb(11.5)
                                .gap(14.0)
                                .child(
                                    row().key("sr-lighttheme")
                                        .w_full()
                                        .items_center()
                                        .gap(18.0)
                                        .child(text(active_slot.to_string()).font(type_::ui_lg()).color(k.c.text_base))
                                        .child(el().key("sr-lt-sp").grow(1.0))
                                        .child(text("Import".to_string()).font(type_::body()).color(k.c.text_muted))
                                        .child(text("Copy".to_string()).font(type_::body()).color(k.c.text_muted))
                                        .child(
                                            row().key("sr-lt-preset")
                                                .w(208.0)
                                                .h(28.0)
                                                .px(8.0)
                                                .gap(8.0)
                                                .radius(8.0)
                                                .items_center()
                                                .fill(panel_bg)
                                                .border(1.0, sep_color)
                                                .child(
                                                    el().key("sr-lt-aa")
                                                        .size(18.0, 18.0)
                                                        .radius(9999.0)
                                                        .fill(preview_bg)
                                                        .border(1.0, sep_color)
                                                        .center()
                                                        .child(text("Aa").font(rune::TextStyle::new(9.0, 600.0)).color(crate::theme::c(accent_hex))),
                                                )
                                                .child(text("Synara".to_string()).font(type_::ui_lg_regular()).color(k.c.text_base)),
                                        ),
                                )
                                .child(text(match (mode_lc.as_str(), s_dark_theme) {
                                    ("system", true) => "System is currently using this dark slot.",
                                    ("system", false) => "System is currently using this light slot.",
                                    _ => "This is the active theme right now.",
                                }).font(type_::ui_sm()).color(k.c.text_muted))
                                .child(
                                    row().key("sr-accent-preview")
                                        .mt(-2.5)
                                        .w_full()
                                        .px(13.0)
                                        .h(52.0)
                                        .radius(10.0)
                                        .fill(preview_bg)
                                        .border(1.0, sep_color)
                                        .items_center()
                                        .child(
                                            el().key("sr-ap-l").grow(1.0).child(
                                                text("Synara".to_string()).font(type_::ui_lg_regular()).color(k.c.text_base),
                                            ),
                                        )
                                        .child(
                                            el().key("sr-ap-pill")
                                                .px(12.0)
                                                .py(4.0)
                                                .radius(6.0)
                                                .fill(crate::theme::c(accent_hex).alpha(0.08))
                                                .child(text("Accent preview".to_string()).font(type_::body().lh(type_::body().size * 1.375)).color(crate::theme::c(accent_hex))),
                                        ),
                                ),
                        )
                        .child(el().key("sr-tc-d1").w_full().h(1.0).fill(sep_color))
                        .child(el().key("sr-cap-accent-w").w_full().px(12.0).py(10.0).child(color_capsule("sr-cap-accent", "Accent", accent_hex, true, k)))
                        .child(el().key("sr-tc-d2").w_full().h(1.0).fill(sep_color))
                        .child(el().key("sr-cap-bg-w").w_full().px(12.0).py(10.0).child(color_capsule("sr-cap-bg", "Background", bg_hex, s_dark_theme, k)))
                        .child(el().key("sr-tc-d3").w_full().h(1.0).fill(sep_color))
                        .child(el().key("sr-cap-fg-w").w_full().px(12.0).py(10.0).child(color_capsule("sr-cap-fg", "Foreground", fg_hex, !s_dark_theme, k)))
                        .child(el().key("sr-tc-d4").w_full().h(1.0).fill(sep_color))
                        .child(theme_font_row(s, k, false))
                        .child(el().key("sr-font-divider").w_full().h(1.0).fill(sep_color))
                        .child(theme_font_row(s, k, true)),
                )
                .child(subhead("Appearance effects"))
                .child(card("sb-ae-card", vec![
                    tog("translucent-sidebar", "Translucent sidebar", "Blend the sidebar with the desktop wallpaper using native system vibrancy."),
                    seg("sb-bgstyle", "Empty chat background", "Pick what renders behind an empty thread: the temple artwork, a soft gradient, or nothing.", &["Temple", "Gradient", "Off"], s.appearance_bg_style, "bgstyle", 0),
                    intensity_slider("sb-bgintensity", "Backdrop intensity", "How strongly the empty-chat backdrop artwork shows through."),
                    tog("trail-sound", "Message trail sound", "Make the message marks on the left of long threads play a soft tick as they pass."),
                ]))
                .child(subhead("Typography and spacing"))
                .child(card("sb-ts-card", vec![
                    tog("system-ui-font", "Use system UI font", "Ignore the theme's custom UI font and render interface text in the platform default."),
                    seg("sb-density", "UI density", "Control spacing in the sidebar, composer, chat gutters and lists.", &["Compact", "Comfortable", "Spacious"], s.appearance_density, "density", 1),
                    seg("sb-chatwidth", "Chat width", "Control how wide the chat column grows. Wide and full give tables more room.", &["Standard", "Wide", "Full"], s.appearance_chat_width, "chatwidth", 0),
                    typography_row(
                        "sb-base-font-size",
                        "Base font size",
                        "Adjust text size across the app and chat.",
                        font_size_control.into(),
                        s.chat_font_size_px != crate::type_scale::DEFAULT_SIZE,
                        "fontsize",
                    ),
                    typography_row(
                        "sb-terminal-font-size",
                        "Terminal font size",
                        "Adjust terminal text independently from the app and chat font size.",
                        terminal_font_size_control,
                        s.terminal_font_size_px != crate::terminal_emulator::TERMINAL_DEFAULT_FONT_SIZE,
                        "termfontsize",
                    ),
                    typography_row(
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
                let failed = s.providers_failed.iter().any(|p| p == prov);
                let nmodels = s.models.iter().filter(|m| m.provider == prov).count();
                let known = nmodels > 0 || failed || prov == "codex" || prov == "claudeAgent";
                let prow = s.provider_rows
                    .iter()
                    .find(|r| r.provider == prov && r.instance_id == prov)
                    .or_else(|| s.provider_rows.iter().find(|r| r.provider == prov || (prov == "claudeAgent" && r.provider == "claude")));
                let has_update = prow.map(|r| r.update_available).unwrap_or(false);
                let on = provider_enabled(s, prov);
                let sign_in_instance = if matches!(prov, "codex" | "claudeAgent" | "cursor" | "devin" | "antigravity" | "grok" | "droid" | "opencode" | "pi" | "omp") {
                    prow.filter(|r| r.installed && r.auth_status != "authenticated")
                        .map(|r| if r.instance_id.is_empty() { prov.to_string() } else { r.instance_id.clone() })
                } else {
                    None
                };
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
                                .font(type_::body())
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
                                .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
                                .child(
                                    text(status).font(type_::mono_caption()).color(if failed { k.c.text_faint } else { k.c.text_muted }),
                                ),
                        )
                        .child(
                            rune_kit::Switch::new(on).hide_label()
                                .on_toggle(move |s: &mut ShellState| {
                                    toggle_provider_enabled(s, prov);
                                })
                                .build(k),
                        )
                        .child(if let Some(instance) = sign_in_instance.clone() {
                            let prov_signin = prov.to_string();
                            let label_signin = label.to_string();
                            el().key(format!("prov-signin-{prov}"))
                                .role("button")
                                .label("Sign in")
                                .px(10.0)
                                .py(4.0)
                                .center()
                                .radius(7.0)
                                .border(1.0, k.c.border_base)
                                .fill(k.c.layer_02)
                                .child(
                                    text("Sign in".to_string())
                                        .font(type_::mono_caption())
                                        .color(k.c.text_base),
                                )
                                .on_press(move |_s: &mut ShellState| {
                                    crate::commands::send(crate::commands::ShellCommand::OpenProviderSignIn(
                                        prov_signin.clone(),
                                        instance.clone(),
                                        label_signin.clone(),
                                    ));
                                })
                                .into()
                        } else {
                            el().key(format!("prov-nosignin-{prov}")).w(0.0).h(0.0).into()
                        })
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
                                        .font(type_::mono_caption())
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
                                        .font(type_::mono_caption())
                                        .color(k.c.text_muted),
                                )
                                .on_press(|_s: &mut ShellState| {
                                    crate::commands::send(crate::commands::ShellCommand::RefreshProviders);
                                }),
                        ),
                )
                .child(set_card("sb-providers-card", k, density_scale, vec![listc.into()]))
                .child(set_subhead("Claude", k))
                .child(set_card(
                    "sb-claude-cache-card",
                    k,
                    density_scale,
                    vec![
                        claude_binary_path_setting_row(s, k),
                        claude_home_path_setting_row(s, k),
                        claude_artifacts_setting_row(s, k),
                        claude_cache_resume_setting_row(s, k),
                    ],
                ))
                .into()
        }
        "general" => col().key("sb-general")
            .gap(4.0)
            .child(set_subhead("New chats", k).mb(2.5))
            .child(set_card("sb-gen-newchats", k, density_scale, vec![
                default_new_chat_account_row(s, k),
                general_select(Menu::Threads, "Pick the default workspace mode for newly created draft threads.", s, k),
            ]))
            .children(s.general.power_available.then(|| [
                set_subhead("Power", k).mb(2.0),
                set_card("sb-gen-power", k, density_scale, vec![
                    segmented_setting(
                        "Keep computer awake",
                        "Uses macOS caffeinate. On: Keep this computer awake at all times. Agent: Keep this computer awake while an agent is working. Off: Let the system sleep normally.",
                        Some(&s.general.power_status),
                        &general::POWER.map(|(_, label)| label),
                        s.general.power_index,
                        Some(Segment::Power),
                        k,
                    ),
                ]),
            ]).into_iter().flatten())
            .child(set_subhead("Time", k).mb(2.0))
            .child(set_card("sb-gen-time", k, density_scale, vec![
                general_select(Menu::Time, "System default follows your browser or OS clock preference.", s, k),
            ]))
            .child(set_subhead("Getting started", k).mb(2.0))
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
                #[cfg(target_os = "macos")]
                if s.island.supported() && crate::island::needs_alto(s) {
                    set_row_action("Notch island", "Show chat activity in the notch. Included with Synara Alto.", "View Alto plans", k, |s| select_settings_section(s, "alto"))
                } else if s.island.supported() {
                    set_tog("notch-island", "Notch island", "Show chat activity at the top of the screen, in the notch or as a small pill on displays without one. Hover it to see your chats.", k, toggles)
                } else {
                    el().into()
                },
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
                segmented_setting("Follow-up behavior", "Choose whether messages sent during an active turn wait in the queue or steer the current run. Ctrl/Cmd+Enter uses the opposite behavior for one message.",
                    None, &["Queue", "Steer"], usize::from(s.general.follow_up == "steer"), Some(Segment::FollowUp), k),
                segmented_setting("Side chat expiry", "Expire a side chat after it sits idle, unviewed and not running, for this long. Expired side chats are read-only and unload their provider session.",
                    None, &["1 hour", "24 hours", "Never"], s.general.sidechat_expiry, Some(Segment::SidechatExpiry), k),
                general_select(Menu::TitleWords, "Auto-generated thread titles use at most this many words. Titles you set yourself are not changed.", s, k),
                segmented_setting("Enter while dictating", "Choose what Enter does while a voice note is recording: stop and transcribe into the composer, or stop and send the message once it is transcribed.", None, &["Stop", "Stop and send"], usize::from(s.general.voice_enter == "send"), Some(Segment::VoiceEnter), k),
                set_tog("chats-stream", "Assistant output", "Show token-by-token output while a response is in progress.", k, toggles),
                set_tog("chats-fold", "Fold finished turns", "Hide a finished turn's tool calls and intermediate messages behind a single \"Worked for…\" line. A turn stays open while it runs or while its background subagents are active.", k, toggles),
                set_tog("chats-move-top", "Move sent messages to top", "Move each sent message to the top of the conversation. Turn off to keep it at the bottom and follow replies as they stream.", k, toggles),
                set_tog("chats-suggestions", "Show suggestions", "After a reply finishes, show a predicted next message in the empty composer. Press Tab to insert it as a draft you can edit before sending.", k, toggles),
            ]))
            .child(set_subhead("Composer", k))
            .child(set_card("sb-chats-composer", k, density_scale, vec![
                set_tog("chats-effort-slider", "Show effort slider in the composer", "Show effort as a slider at the bottom of the composer's model picker, with fast mode and reset controls.", k, toggles),
                set_effort_display_row(k, toggles),
            ]))
            .child(set_subhead("Changes", k))
            .child(set_card("sb-chats-changes", k, density_scale, vec![
                set_tog("chats-diff-wrap", "Diff line wrapping", "Set the default wrap state when the diff panel opens.", k, toggles),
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
                            rune::text_input(&s.shortcuts_search_input, type_::body())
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
                        .font(type_::body())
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
        "usage" if s.analytics.active => analytics::panel(s, k, density_scale),
        "usage" => col().key("sb-usage")
            .gap(4.0)
            .child(analytics::tabs(s,k))
            .child(set_subhead("Sidebar · up to 4 accounts", k))
            .child(set_card("sb-usage-providers", k, density_scale, usage::available(s)
                .map(|account| usage_account(s, account, k))
                .collect::<Vec<_>>()))
            .child(set_card("sb-usage-sidebar", k, density_scale, vec![
                segmented_setting("Sidebar usage rings", "Show both limits as two rings, or a single ring for one of them.", None, &["Both", "5h", "Weekly"],
                    usage::WINDOWS.iter().position(|w| *w == s.rail_usage.window).unwrap_or(0), Some(Segment::UsageWindow), k),
            ]))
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
            .child(set_subhead("When you hit a limit", k))
            .child(set_card("sb-usage-limits", k, density_scale, vec![
                set_tog("usage-rate-warnings", "Rate limit warnings", "Warn when a provider reports that you are close to a rate limit.", k, toggles),
            ]))
            .child(set_subhead("Provider usage", k))
            .child(set_card("sb-usage-details", k, density_scale, {
                let mut cards = vec![set_row_action("Provider usage",
                    if s.rail_usage.failed { "Could not load provider usage." }
                    else if s.rail_usage.loading { "Loading provider usage…" }
                    else { "Usage is read locally from each provider CLI." }, "Refresh", k, usage::refresh)];
                cards.extend(usage::available(s).filter_map(|a| usage::details(s,a,k,false)));
                cards
            }))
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
                        text(label.to_string()).font(type_::body()).color(k.c.text_base),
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
                    text(txt.to_string()).font(type_::section()).color(k.c.text_faint),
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
                    text(txt.to_string()).font(type_::mono_caption()).color(k.c.text_faint),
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
                                    .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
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
                        .font(type_::mono_caption())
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
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                ),
                trow("topbar-handoff", "Hand off"),
                el().key("ltb-cap2").w_full().pb(4.0).child(
                    text("Show the Hand off button in the chat top bar. Handoff stays available from a thread's sidebar menu and the composer's model picker.".to_string()).w(560.0).wrap()
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                ),
                trow("topbar-project-actions", "Project actions"),
                el().key("ltb-cap3").w_full().pb(4.0).child(
                    text("Show the selected project's actions in the chat top bar. When off, actions still run from their keybindings and the Environment panel's Actions section.".to_string()).w(560.0).wrap()
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                ),
            ]);
            let org_card = set_card("sb-layout-org", k, density_scale, vec![
                general_select(Menu::ProjectOrder, "Controls how projects are arranged in the main sidebar.", s, k),
                general_select(Menu::ThreadOrder, "Controls how threads are arranged inside each project in the main sidebar.", s, k),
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

        "connectors" => connectors::panel(s, k),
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
                .child(set_card("sb-computer-abilities", k, density_scale, permission_rows(s, k)))
                .into()
        },
        "integrations" => integrations::panel(s, k, density_scale),
        #[cfg(target_os = "macos")]
        "appsnap" if s.island.supported() => {
            use crate::appsnap;
            let mut capture = vec![
                set_tog("appsnap-enabled", "Enable AppSnap", s.appsnap.status(), k, toggles),
                set_row_action("Shortcut", &s.appsnap.label(), if s.appsnap.recording { "Press two keys…" } else { "Change shortcut" }, k, |s| {
                    s.appsnap.recording = !s.appsnap.recording;
                    s.appsnap.error.clear();
                }),
            ];
            if s.appsnap.shortcut.is_some() {
                capture.push(set_row_action("Default shortcut", "⌥ left + ⌥ right", "Reset shortcut", k, appsnap::default_shortcut));
            }
            capture.push(settings_row("Destination", "Automatic", k));
            capture.push(set_tog("appsnap-sound", "Capture sound", "Play a short shutter cue when a window is captured.", k, toggles));
            capture.push(set_row_action("Preview sound", "", "Preview", k, |_| appsnap::play()));
            let permissions = permission_rows(s, k);
            col().key("sb-appsnap").gap(4.)
                .child(settings_caption("Press your two-key shortcut while another app is active to attach its window to your most recent chat.", k))
                .child(set_subhead("Capture", k))
                .child(set_card("sb-appsnap-main", k, density_scale, capture))
                .child(set_subhead("Permissions", k))
                .child(set_card("sb-appsnap-permissions", k, density_scale, permissions))
                .into()
        }
        "appsnap" => settings_caption("AppSnap requires the Synara desktop app on macOS.", k),
        "archive" => col().key("sb-archive-unreachable").into(),
        "synbot" => crate::mates::settings(s, k),
        "profile" => profile::body(s, k, density_scale),
        "accounts" => profile::accounts(s, k, density_scale),
        "models" => {
            let mut rows: Vec<El> = Vec::new();
            for m in s.models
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
                    writing_style_row(s, k),
                    set_tog("models-attribution", "Add Synara attribution", "Adds a \"Created with Synara\" link to the end of pull request descriptions that Synara creates. Commits and branch names are never changed.", k, toggles),
                    git_model_row(s, k),
                ]))
                .child(set_subhead("Custom models", k))
                .child(set_card("sb-models-custom", k, density_scale, vec![
                    custom_models_settings_row(s, k),
                ]))
                .child(set_subhead("Available models", k))
                .child(set_card("sb-models-card", k, density_scale, rows))
                .into()
        }
        "skills" => {
            let catalog = &s.skill_catalog;
            col().key("sb-skills")
                .gap(4.0)
                .child(set_subhead("Portable skills & plugins", k))
                .child(set_card("sb-skills-folder", k, density_scale, vec![
                    settings_row("Synara skills folder", &catalog.count(), k),
                    settings_caption("Skills placed here are available on every provider. When a provider already ships its own copy of a skill, that copy is used, otherwise Synara's copy is the fallback.", k),
                    row().key("sb-skills-browse-row")
                        .w_full()
                        .py(6.0)
                        .items_center()
                        .child(el().shrink().child(text(catalog.folder.clone()).font(type_::mono_caption()).color(k.c.text_muted).truncate()))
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
                                .child(text("Open Plugin Library →").font(type_::mono_caption()).color(k.c.text_base))
                                .on_press(|s: &mut ShellState| {
                                    s.plugins_provider_filter = plugin_library_preferred_provider(s);
                                    s.surface = "plugins".into();
                                    crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                                }),
                        )
                        .into(),
                ]))
                .child(skills::sections(catalog, k, density_scale))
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
            .child(set_subhead("Preferences", k))
            .child(set_card("sb-adv-preferences", k, density_scale, vec![
                set_tog("quit-ask", "Ask before quitting", "Show the quit question while chats are running. When this is off, quitting never asks.", k, toggles),
            ]))
            .child(set_subhead("Developer tools", k))
            .child(recovery::panel(s, k, density_scale))
            .into(),
        "worktrees" => col().key("sb-worktrees")
            .gap(4.0)
            .child(set_subhead("Defaults", k))
            .child(set_card("sb-wt-conv", k, density_scale, vec![
                set_tog("wt-fetch", "Fetch before creating worktrees", "Start new worktrees from the latest remote commit of their base branch. Your local branch doesn't move. When off, they start from the local branch as it is.", k, toggles),
                set_tog("wt-delete-on-archive", "Delete worktree on archive", "After Archive's Undo period, remove a clean worktree only if the task has stopped and no other task uses it. Its branch remains available for recovery.", k, toggles),
            ]))
            .child(worktrees::panel(s, k, density_scale))
            .into(),
        "about" => col().key("sb-about")
            .gap(4.0)
            .child(set_subhead("About", k))
            .child(set_card("sb-about-versions", k, density_scale, vec![
                row().key(setting_row_anchor_id("Version")).w_full().items_center()
                    .child(col().grow(1.).gap(2.)
                        .child(setting_title("Version", None, k))
                        .child(settings_caption("Current application version.", k)))
                    .child(text(crate::desktop_identity::version()).font(type_::mono_caption()).color(k.c.text_muted)).into(),
                set_row_action("Release history", "A running log of every update, newest first. Same notes the post-update dialog shows, kept here so you can revisit them any time.", "View release history", k, releases::open_history),
            ]))
            .into(),
        _ => col().key(format!("sb-{section}"))
            .child(
                text("Nothing here yet.".to_string())
                    .font(type_::body())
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
        .px(1.0)
        .items_center()
        .child(
            el().key(format!("{key}-l")).grow(1.0).child(
                text(label.to_string()).font(type_::body()).color(k.c.text_base),
            ),
        )
        .child(
            row().key(format!("{key}-cap"))
                .w(176.0)
                .h(32.0)
                .px(10.0)
                .gap(8.0)
                .radius(8.0)
                .items_center()
                .fill(swatch)
                .border(1.0, text_col.alpha(0.32))
                .child(
                    el().key(format!("{key}-dot"))
                        .size(19.0, 19.0)
                        .radius(9999.0)
                        .border(1.0, text_col.alpha(0.35)),
                )
                .child(
                    text(hex.to_ascii_uppercase())
                        .font(type_::body())
                        .color(text_col),
                ),
        )
        .into()
}

fn theme_font_row(s: &ShellState, k: &Kit, code: bool) -> El {
    let slot = usize::from(s.ui_dark_theme());
    let fonts = &s.theme_fonts[slot];
    let (key, label, placeholder, input) = if code {
        ("code", "Code font", "\"JetBrains Mono\"", &fonts.code)
    } else {
        ("ui", "UI font", "System default", &fonts.ui)
    };
    let system_ui = s.settings_toggles.get("system-ui-font") == Some(&true);
    let mut control = col().key(format!("theme-{key}-control"))
        .items_end()
        .gap(4.0)
        .child(
            el().key(format!("theme-{key}-box"))
                .w(224.0)
                .h(32.0)
                .px(10.0)
                .radius(8.0)
                .items_center()
                .border(1.0, if input.focused { k.c.border_focus } else { k.c.border_base })
                .child(
                    rune::text_input(input, type_::body())
                        .key(format!("theme-{key}-input"))
                        .label(label)
                        .placeholder(placeholder, k.c.text_faint)
                        .color(k.c.text_base)
                        .w_full()
                        .on_edit(move |s: &mut ShellState| {
                            let fonts = &mut s.theme_fonts[slot];
                            if code { &mut fonts.code } else { &mut fonts.ui }
                        })
                        .on_input_change(|s: &mut ShellState, _tx| {
                            s.applied_font_slot = None;
                            save_appearance_settings(s);
                        }),
                ),
        );
    if !code && system_ui {
        control = control.child(
            text("Use system UI font is on; theme fonts are not applied.")
                .font(type_::ui_sm())
                .color(k.c.text_muted)
                .max_w(400.0)
                .wrap(),
        );
    }
    row().key(format!("theme-{key}-row"))
        .w_full()
        .items_center()
        .px(13.0)
        .py(10.0)
        .child(el().key(format!("theme-{key}-label")).grow(1.0)
            .child(text(label).font(type_::body()).color(k.c.text_base)))
        .child(control)
        .into()
}

fn theme_thumb(kind: &str, active: bool, current_dark: bool, k: &Kit) -> El {
    let active_border = if current_dark { crate::theme::c("#fcfcfc") } else { crate::theme::c("#171717") };
    let light_outer = crate::theme::c("#e9e9e9");
    let light_card = crate::theme::c("#ffffff");
    let light_line = crate::theme::c("#e3e3e3");
    let dark_outer = crate::theme::c("#5f5f5f");
    let dark_card = crate::theme::c("#2c2c2c");
    let dark_inner = crate::theme::c("#3a3a3a");
    let dark_line = crate::theme::c("#686868");
    // The System thumbnail splits a single window down the middle.
    let half = |dark: bool, left: bool| -> El {
        let side = if left { "left" } else { "right" };
        let key = format!("tt-{kind}-{side}");
        let (outer, card, inner, line) = if dark {
            (dark_outer, dark_card, dark_inner, dark_line)
        } else {
            (light_outer, crate::theme::c("#f6f6f6"), light_card, light_line)
        };
        let inset = |width| if left { (width, 0.0) } else { (0.0, width) };
        let (pl, pr) = inset(15.0);
        let (tl, tr) = inset(10.0);
        let (inner_left, inner_right) = inset(14.0);
        col().key(key.clone())
            .grow(1.0)
            .min_w(0.0)
            .fill(outer)
            .pt(18.0).pl(pl).pr(pr)
            .child(
                col().key(format!("{key}-window"))
                    .grow(1.0)
                    .corners([tl, tr, 0.0, 0.0])
                    .fill(card)
                    .pt(15.0).pl(inner_left).pr(inner_right)
                    .gap(4.0)
                    .child(
                        row().key(format!("{key}-title"))
                            .children(left.then(|| el().key(format!("{key}-space")).grow(1.0)))
                            .child(el().key(format!("{key}-title-line")).w(30.0).h(4.0).fill(if dark { crate::theme::c("#a6a6a6") } else { crate::theme::c("#cfcfcf") })),
                    )
                    .child(
                        row().key(format!("{key}-rule"))
                            .children(left.then(|| el().key(format!("{key}-indent")).grow(1.0)))
                            .child(el().key(format!("{key}-rule-line")).w(44.0).h(3.0)
                                .fill(if dark { crate::theme::c("#7c7c7c") } else { crate::theme::c("#e0e0e0") })),
                    )
                    .child(
                        col().key(format!("{key}-body"))
                            .mt(7.0).pt(9.0).pl(if left { 13.0 } else { 15.0 })
                            .grow(1.0)
                            .corners([tl, tr, 0.0, 0.0])
                            .fill(inner)
                            .gap(17.5)
                            .children((0..3).filter(|_| left || kind == "System").map(|i| {
                                el().key(format!("{key}-line-{i}"))
                                    .w(38.0).h(4.0).radius(2.0).fill(line)
                            })),
                    ),
            )
    };
    let body = row().key(format!("tt-preview-{kind}"))
        .w_full().h_full()
        .clip_rounded(9.0)
        .child(half(kind == "Dark", true))
        .child(half(kind != "Light", false));
    let kind_owned = kind.to_string();
    let card = el().key(format!("tt-card-{kind}"))
        .w(0.0).grow(1.0).min_w(0.0)
        .role("button")
        .label(format!("{kind} theme"))
        .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
            set_theme_mode_preference(s, tx, &kind_owned.to_ascii_lowercase());
        });
    card.child(
        col().key(format!("tt-col-{kind}"))
            .w_full().gap(6.0)
            .child(
                el().key(format!("tt-frame-{kind}"))
                    .w_full().h(143.0).px(5.0).py(5.0)
                    .radius(12.0)
                    .border(2.0, if active { active_border } else { Color::TRANSPARENT })
                    .center()
                    .child(body),
            )
            .child(
                row().key(format!("tt-label-{kind}")).w_full().center().child(
                    text(kind.to_string()).font(type_::body().lh(type_::body().size * 1.375)).color(if active { k.c.text_base } else { k.c.text_muted }),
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
                text(label.to_string()).font(type_::body()).color(k.c.text_base),
            ),
        )
        .child(
            text(value.to_string()).font(type_::body()).color(k.c.text_muted),
        )
        .into()
}

fn settings_caption(label: &str, k: &Kit) -> El {
    el().key(format!("sgc-{label}"))
        .w_full()
        .pb(6.0)
        .child(
            text(label.to_string()).w(560.0).wrap().font(type_::mono_caption()).color(k.c.text_muted),
        )
        .into()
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
                            .child(text(title.to_string()).font(type_::body()).color(k.c.text_base))
                            .child(text(price).font(type_::mono_caption()).color(k.c.text_muted)),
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
                                    .font(type_::body())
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
                            .child(text(title.to_string()).font(type_::body()).color(k.c.text_base))
                            .child(text(desc.to_string()).font(type_::mono_caption()).color(k.c.text_muted)),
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
                                    .font(type_::body())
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
            .child(text(status_copy).font(type_::body()).color(k.c.text_base))
            .child(el().key("sb-alto-spacer").grow(1.0))
            .child(
                el().key("sb-alto-manage-btn")
                    .role("button")
                    .label("Manage billing")
                    .px(12.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(k.c.text_base)
                    .child(text("Manage billing").font(type_::body()).color(k.c.bg_base))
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
            .child(text("Sign in to subscribe").font(type_::body()).color(k.c.text_base))
            .child(el().key("sb-alto-spacer").grow(1.0))
            .child(
                el().key("sb-alto-refresh-btn")
                    .role("button")
                    .label("Refresh")
                    .px(10.0)
                    .py(5.0)
                    .radius(8.0)
                    .fill(k.c.layer_02)
                    .child(text("Refresh").font(type_::body()).color(k.c.text_muted))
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
                    .child(text("Sign in").font(type_::body()).color(k.c.bg_base))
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
                .font(type_::body())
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
                    .child(text("Refresh").font(type_::body()).color(k.c.bg_base))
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

pub(super) fn general_menu_overlay(menu: Menu, k: &Kit) -> El {
    let mut panel = motion::popover_motion(
        col().key("general-menu")
            .w(if matches!(menu, Menu::Time) { 160.0 } else { 176.0 })
            .px(4.0)
            .py(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    );
    for &(value, label) in menu.choices() {
        panel = panel.child(
            row().key(format!("general-option-{value}"))
                .role("button")
                .label(label)
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| menu.select(s, value)),
        );
    }
    let anchor = if menu == Menu::SidebarOrder {
        "proj-h-sort".to_string()
    } else {
        format!("src-{}-c", menu.title())
    };
    let popover = rune_kit::popover::anchored(k, panel, &anchor, rune_kit::Placement::BottomEnd, 4.0);
    el().key("general-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| s.general.menu = None)
        .child(popover)
}

pub(super) fn default_account_menu_overlay(s: &ShellState, k: &Kit) -> El {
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
                        .child(text(label.clone()).font(type_::body()).color(k.c.text_base).truncate()),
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

pub(super) fn custom_model_provider_menu_overlay(s: &ShellState, k: &Kit) -> El {
    if !s.custom_model_provider_menu_open {
        return el().key("custom-model-provider-menu-none");
    }
    let providers = custom_model_editor_providers(s);
    let active_provider = providers
        .iter()
        .copied()
        .find(|provider| *provider == s.custom_model_provider)
        .or_else(|| providers.first().copied());
    let mut panel = motion::popover_motion(
        col().key("custom-model-provider-menu")
            .w(180.0)
            .max_h(300.0)
            .scroll(rune::ScrollSpec::default())
            .py(4.0)
            .px(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    );
    for provider in providers {
        let label = provider_display_name(provider).to_string();
        let selected = Some(provider) == active_provider;
        panel = panel.child(
            row().key(format!("custom-model-provider-option-{provider}"))
                .role("button")
                .label(&label)
                .focusable(true)
                .press_on_return()
                .tab_always(true)
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .fill(if selected { k.c.layer_02 } else { rune::Color::TRANSPARENT })
                .hover_fill(k.c.layer_02)
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.custom_model_provider = provider.to_string();
                    s.custom_model_provider_menu_open = false;
                }),
        );
    }
    let menu = rune_kit::popover::anchored(
        k,
        panel,
        "custom-model-provider-select",
        rune_kit::Placement::BottomStart,
        4.0,
    );
    el().key("custom-model-provider-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| {
            s.custom_model_provider_menu_open = false;
        })
        .child(menu)
        .into()
}

pub(super) fn settings_restore_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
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
        .child(text(body).wrap().font(type_::body()).color(k.c.text_muted))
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
                        .child(text("No".to_string()).font(type_::body()).color(k.c.text_base))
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
                        .child(text("Yes".to_string()).font(type_::body()).color(crate::theme::c("#ffffff")))
                        .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
                            restore_default_settings(s, tx);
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

#[cfg(test)]
mod settings_search_tests;
