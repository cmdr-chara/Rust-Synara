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
