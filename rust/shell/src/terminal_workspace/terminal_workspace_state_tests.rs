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
fn terminal_snapshot_replay_applies_preamble_before_history() {
    let mut s = ShellState::default();
    s.set_terminal_output_with_replay_for(
        "thread-a",
        "default",
        "alpha".into(),
        2,
        "\u{1b}[?1h\u{1b}[?66h\u{1b}[?2004h",
    );
    assert_eq!(s.terminal_output_for("thread-a", "default"), "alpha");
    let emulator = s
        .terminal_emulator_for("thread-a", "default")
        .expect("terminal emulator");
    assert!(emulator.application_cursor());
    assert!(emulator.screen().application_keypad());
    assert!(emulator.bracketed_paste());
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
