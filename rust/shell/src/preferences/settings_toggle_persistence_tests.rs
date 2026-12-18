use crate::accounts::toggle_provider_in_disabled_list;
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
    object.insert("uiDensity".into(), serde_json::json!("compact"));
    object.insert("defaultProvider".into(), serde_json::json!("claudeAgent"));
    object.insert("defaultProviderInstanceId".into(), serde_json::json!("account-2"));
    object.insert("terminalFontSizePx".into(), serde_json::json!(16));
    object.insert("chatFontSizePx".into(), serde_json::json!(19));
    object.insert("darkThemeFonts".into(), serde_json::json!({"code": "Menlo"}));
    let mut state = ShellState::default();
    apply_settings_object(&mut state, &object);
    assert_eq!(state.appearance_density, 0);
    assert_eq!(state.default_provider, "claudeAgent");
    assert_eq!(state.default_provider_instance_id, "account-2");
    assert_eq!(state.terminal_font_size_px, 16);
    assert_eq!(state.chat_font_size_px, 18);
    assert_eq!(state.theme_fonts[1].code.text, "Menlo");
    assert!(state.theme_fonts[0].code.text.is_empty());
    assert!(settings_restore_changed_labels(&state).contains(&"Theme fonts"));
    let toggles = state.settings_toggles;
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
    assert_eq!(object.get("composerEffortBars").and_then(serde_json::Value::as_bool), Some(true));
    assert_eq!(object.get("composerEffortLabel").and_then(serde_json::Value::as_bool), Some(true));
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
fn archive_worktree_delete_toggle_is_client_persisted() {
    let mut toggles = default_layout_toggles();
    toggles.insert("wt-delete-on-archive".into(), true);
    let mut object = serde_json::Map::new();
    insert_settings_toggles_into_object(&toggles, &mut object);
    assert_eq!(
        object
            .get("archiveDeletesOrphanedWorktree")
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    let mut restored = default_layout_toggles();
    merge_settings_toggles_from_object(&mut restored, &object);
    assert_eq!(restored.get("wt-delete-on-archive"), Some(&true));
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
    s.settings_toggles.insert("chats-effort-label".into(), false);
    assert!(settings_restore_changed_labels(&s).contains(&"Effort in the composer"));
    apply_default_settings_state(&mut s);
    assert_eq!(s.settings_toggles.get("chats-confirm-archive"), Some(&false));
    assert_eq!(s.settings_toggles.get("usage-side-codex"), Some(&true));
    assert_eq!(s.settings_toggles.get("chats-effort-label"), Some(&true));
}
