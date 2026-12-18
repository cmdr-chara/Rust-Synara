use crate::state;
use super::*;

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
        id: Default::default(),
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
