use crate::claude_settings::{ClaudeTextSetting, commit_claude_text_setting};
use crate::{dispatch_keybinding_command, state};
use crate::settings::settings_search_entries;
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
fn native_path_query_switches_palette_to_folder_rows() {
    let mut s = palette_fixture();
    s.sidebar_palette_open = true;
    let (parent, administrator, public) = if cfg!(windows) {
        (r"C:\Users\", r"C:\Users\Administrator", r"C:\Users\Public")
    } else {
        ("/Users/", "/Users/Administrator", "/Users/Public")
    };
    s.sidebar_palette_input = rune::TextEdit::new(parent);
    s.sidebar_palette_browse_entries = vec![
        ("Administrator".into(), administrator.into()),
        ("Public".into(), public.into()),
    ];
    let rows = sidebar_palette_rows(&s);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].target, SidebarPaletteTarget::BrowseUp);
    assert_eq!(rows[1].target, SidebarPaletteTarget::Folder(administrator.into()));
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
        id: Default::default(),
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
        id: Default::default(),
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
fn artifact_settings_entry_is_searchable_in_palette() {
    let mut s = palette_fixture();
    s.sidebar_palette_input = rune::TextEdit::new("slides artifact");
    let rows = sidebar_palette_rows(&s);
    let row = rows
        .iter()
        .find(|row| {
            matches!(row.target, SidebarPaletteTarget::Settings(entry) if entry.title == "Artifacts and /slides")
        })
        .expect("artifact settings row");
    assert_eq!(row.group, "Settings");
    assert_eq!(row.meta, "Providers");
}

#[test]
fn claude_text_settings_commit_only_when_the_draft_changes() {
    let mut s = palette_fixture();
    assert!(!commit_claude_text_setting(&mut s, ClaudeTextSetting::BinaryPath));
    s.claude_binary_path_input = rune::TextEdit::new("C:/tools/claude-alt.cmd");
    assert!(commit_claude_text_setting(&mut s, ClaudeTextSetting::BinaryPath));
    assert_eq!(s.claude_binary_path_committed, "C:/tools/claude-alt.cmd");
    assert!(!commit_claude_text_setting(&mut s, ClaudeTextSetting::BinaryPath));

    s.claude_home_path_input = rune::TextEdit::new("C:/claude-home");
    assert!(commit_claude_text_setting(&mut s, ClaudeTextSetting::HomePath));
    assert_eq!(s.claude_home_path_committed, "C:/claude-home");
    assert!(!commit_claude_text_setting(&mut s, ClaudeTextSetting::HomePath));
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
