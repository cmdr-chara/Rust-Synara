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
