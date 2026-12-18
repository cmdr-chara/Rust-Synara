use super::*;

#[test]
fn title_context_requires_a_durable_user_message() {
    assert!(build_thread_title_conversation_context(vec![
        ("system".to_string(), "system context".to_string(), None),
        ("assistant".to_string(), "assistant only".to_string(), None),
    ])
    .is_none());
}

#[test]
fn title_context_uses_attachment_metadata_for_empty_user_text() {
    let attachments = json!([
        {"type":"image","name":"auth-error.png"},
        {"type":"file","name":"callback.log"}
    ])
    .to_string();
    let context = build_thread_title_conversation_context(vec![
        ("user".to_string(), String::new(), Some(attachments)),
        (
            "assistant".to_string(),
            "I inspected both attachments.".to_string(),
            None,
        ),
    ])
    .expect("context");
    assert!(context.contains("User: [image: auth-error.png] [file: callback.log]"));
    assert!(context.contains("Assistant: I inspected both attachments."));
}

#[test]
fn title_context_retains_latest_user_within_budget() {
    let mut messages = vec![(
        "user".to_string(),
        "Keep this current objective".to_string(),
        None,
    )];
    for index in 0..11 {
        messages.push((
            "assistant".to_string(),
            format!("answer {index} {}", "x".repeat(2_000)),
            None,
        ));
    }
    let context = build_thread_title_conversation_context(messages).expect("context");
    assert!(context.contains("User: Keep this current objective"));
    assert!(context.len() <= 8_000);
}
