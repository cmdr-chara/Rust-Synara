use super::*;

#[test]
fn group_title_slug_matches_upstream_unicode_and_length_rules() {
    assert_eq!(slugify_group_title("Café Déjà!"), "cafe-deja");
    assert_eq!(slugify_group_title("Alpha---Team"), "alpha-team");
    assert_eq!(slugify_group_title("---"), "group");
    assert_eq!(slugify_group_title("😀"), "group");
    assert_eq!(
        slugify_group_title(&"a".repeat(80)),
        "a".repeat(72)
    );
    assert_eq!(slugify_group_title("Ångström æøå"), "angstrom-a");
}

#[test]
fn project_dispatch_workspace_normalization_matches_upstream_create_and_meta() {
    fn display(path: &std::path::Path) -> String {
        let text = path
            .canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .to_string();
        text.strip_prefix("\\\\?\\")
            .map(str::to_string)
            .unwrap_or(text)
    }

    let base =
        std::env::temp_dir().join(format!("synara-project-normalize-{}", uuid_v4()));
    let extra = base.join("extra");
    std::fs::create_dir_all(&extra).unwrap();
    let create_root_input = base
        .join("missing")
        .join("..")
        .join("created")
        .to_string_lossy()
        .to_string();
    let create_extra_input = base
        .join("extra")
        .join("..")
        .join("extra")
        .to_string_lossy()
        .to_string();
    let create = json!({
        "type": "project.create",
        "workspaceRoot": create_root_input,
        "additionalFolders": [create_extra_input],
        "createWorkspaceRootIfMissing": true,
    });
    let normalized = normalize_project_command_workspace(create.as_object().unwrap())
        .unwrap()
        .expect("project.create must be normalized");
    let created = base.join("created");
    assert_eq!(
        normalized.get("workspaceRoot").and_then(Value::as_str),
        Some(display(&created).as_str())
    );
    assert!(created.is_dir());
    assert_eq!(
        normalized
            .get("additionalFolders")
            .and_then(Value::as_array)
            .and_then(|folders| folders.first())
            .and_then(Value::as_str),
        Some(display(&extra).as_str())
    );
    assert_eq!(
        normalized.get("createWorkspaceRootIfMissing").and_then(Value::as_bool),
        Some(true)
    );

    let missing_input = base
        .join("missing")
        .join("..")
        .join("missing-no-create")
        .to_string_lossy()
        .to_string();
    let missing = json!({
        "type": "project.meta.update",
        "workspaceRoot": missing_input,
    });
    let error = normalize_project_command_workspace(missing.as_object().unwrap())
        .expect_err("missing meta workspace must fail before dispatch");
    let expected = std::path::absolute(base.join("missing-no-create"))
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_eq!(
        error.0,
        format!("Project directory does not exist: {expected}")
    );
    assert!(!base.join("missing-no-create").exists());

    let unrelated = json!({"type": "thread.create"});
    assert!(normalize_project_command_workspace(unrelated.as_object().unwrap())
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn turn_start_normalizes_assistant_selection_attachment_ids() {
    let command = json!({
        "type": "thread.turn.start",
        "threadId": "  Thread.Foo/unsafe space__tail  ",
        "message": {
            "messageId": "m1",
            "text": "use this",
            "attachments": [
                {
                    "type": "assistant-selection",
                    "id": "../client-controlled",
                    "assistantMessageId": "assistant-1",
                    "text": "selected output",
                    "extra": "dropped"
                },
                {"type": "image", "id": "att_v2_keep", "name": "image.png"}
            ]
        }
    });
    let normalized = normalize_dispatch_command(command.as_object().unwrap())
        .unwrap()
        .expect("turn start must be normalized");
    let attachments = normalized
        .get("message")
        .and_then(|message| message.get("attachments"))
        .and_then(Value::as_array)
        .unwrap();
    let selection = attachments[0].as_object().unwrap();
    let generated = selection.get("id").and_then(Value::as_str).unwrap();
    assert!(generated.starts_with("thread-foo-unsafe-space__tail-"));
    assert!(generated.len() > "thread-foo-unsafe-space__tail-".len());
    assert_ne!(generated, "../client-controlled");
    assert_eq!(
        selection.get("assistantMessageId").and_then(Value::as_str),
        Some("assistant-1")
    );
    assert_eq!(
        selection.get("text").and_then(Value::as_str),
        Some("selected output")
    );
    assert!(!selection.contains_key("extra"));
    assert_eq!(attachments[1].get("id").and_then(Value::as_str), Some("att_v2_keep"));

    let unsafe_command = json!({
        "type": "thread.turn.start",
        "threadId": "!!!",
        "message": {
            "attachments": [{
                "type": "assistant-selection",
                "assistantMessageId": "assistant-1",
                "text": "selected output"
            }]
        }
    });
    let error = normalize_dispatch_command(unsafe_command.as_object().unwrap())
        .expect_err("unsafe thread ids must reject attachment id generation");
    assert_eq!(error.0, "Failed to create a safe attachment id.");

    assert_eq!(
        to_safe_thread_attachment_segment(&"x".repeat(100)).map(|segment| segment.len()),
        Some(80)
    );
    assert_eq!(
        to_safe_thread_attachment_segment("a//b---c__d--"),
        Some("a-b-c__d".to_string())
    );
}
