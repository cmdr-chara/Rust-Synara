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
