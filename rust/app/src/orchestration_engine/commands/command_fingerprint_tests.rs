use super::*;

#[test]
fn fingerprint_is_canonical_and_ignores_command_id() {
    let command = json!({
        "type": "project.create",
        "commandId": "command-a",
        "projectId": "p",
        "title": "T",
        "createdAt": "time"
    });
    let (version, fingerprint) =
        fingerprint_orchestration_command(command.as_object().unwrap());
    assert_eq!(version, 1);
    assert_eq!(
        fingerprint,
        "8e26609d5d32a749ce2e39167de8d511eb07c7c04cb72210fe87221c03595e91"
    );

    let mut changed_id = command.as_object().unwrap().clone();
    changed_id.insert("commandId".into(), json!("command-b"));
    assert_eq!(
        fingerprint_orchestration_command(&changed_id).1,
        fingerprint
    );

    let mut changed_content = changed_id.clone();
    changed_content.insert("title".into(), json!("other"));
    assert_ne!(
        fingerprint_orchestration_command(&changed_content).1,
        fingerprint
    );
}

#[test]
fn turn_start_fingerprint_ignores_generated_ids_and_upload_metadata() {
    let with_attachments = |assistant_id: &str, upload_name: &str| {
        json!({
            "type": "thread.turn.start",
            "commandId": "command-a",
            "threadId": "thread-a",
            "message": {
                "messageId": "message-a",
                "role": "user",
                "text": "hello",
                "attachments": [
                    {
                        "type": "assistant-selection",
                        "id": assistant_id,
                        "assistantMessageId": "assistant-a",
                        "text": "selection"
                    },
                    {
                        "type": "image",
                        "id": "att_v2_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "name": upload_name,
                        "mimeType": "image/png",
                        "sizeBytes": upload_name.len()
                    }
                ]
            },
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "createdAt": "2026-07-14T00:00:00.000Z"
        })
    };
    let first = fingerprint_orchestration_command(
        with_attachments("generated-a", "one.png").as_object().unwrap(),
    );
    let second = fingerprint_orchestration_command(
        with_attachments("generated-b", "spoofed.png").as_object().unwrap(),
    );
    assert_eq!(first, second);

    let mut changed = with_attachments("generated-a", "one.png");
    changed["message"]["text"] = json!("goodbye");
    assert_ne!(
        fingerprint_orchestration_command(changed.as_object().unwrap()),
        first
    );
}

#[test]
fn accepted_attachment_retry_requires_the_same_claimed_identity() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE managed_attachment_blobs (
            attachment_id TEXT PRIMARY KEY,
            owner_thread_id TEXT NOT NULL,
            owner_kind TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            claim_message_id TEXT,
            state TEXT NOT NULL
        );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO managed_attachment_blobs \
         (attachment_id, owner_thread_id, owner_kind, owner_id, claim_message_id, state) \
         VALUES ('att_v2_one', 'thread-a', 'local-loopback', 'local-loopback', 'message-a', 'claimed')",
        [],
    )
    .unwrap();
    let command = json!({
        "type": "thread.message.assistant.complete",
        "commandId": "command-a",
        "threadId": "thread-a",
        "messageId": "message-a",
        "attachments": [
            {"type": "assistant-selection", "id": "ignored", "assistantMessageId": "assistant-a", "text": "selection"},
            {"type": "image", "id": "att_v2_one"}
        ]
    });
    validate_accepted_attachment_retry(&conn, command.as_object().unwrap()).unwrap();

    conn.execute(
        "UPDATE managed_attachment_blobs SET claim_message_id = 'other-message' \
         WHERE attachment_id = 'att_v2_one'",
        [],
    )
    .unwrap();
    let error = validate_accepted_attachment_retry(&conn, command.as_object().unwrap())
        .expect_err("changed claim owner must reject the retry");
    assert_eq!(
        error.0,
        "The command ID was already accepted with a different managed attachment set or owner."
    );

    conn.execute(
        "DELETE FROM managed_attachment_blobs WHERE attachment_id = 'att_v2_one'",
        [],
    )
    .unwrap();
    assert!(validate_accepted_attachment_retry(&conn, command.as_object().unwrap()).is_err());

    let no_managed_attachments = json!({
        "type": "thread.turn.start",
        "threadId": "thread-a",
        "message": {
            "messageId": "message-b",
            "attachments": [{
                "type": "assistant-selection",
                "assistantMessageId": "assistant-a",
                "text": "selection"
            }]
        }
    });
    validate_accepted_attachment_retry(&conn, no_managed_attachments.as_object().unwrap())
        .unwrap();
}

#[test]
fn accepted_command_claims_attachments_atomically_with_upstream_reasons() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE managed_attachment_blobs (
            attachment_id TEXT PRIMARY KEY,
            owner_thread_id TEXT NOT NULL,
            owner_kind TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            state TEXT NOT NULL,
            staging_expires_at TEXT,
            claim_command_id TEXT,
            claim_message_id TEXT,
            claimed_at TEXT,
            updated_at TEXT
        );",
    )
    .unwrap();
    let insert = |id: &str, thread: &str, state: &str, expires: Option<&str>, message: Option<&str>| {
        conn.execute(
            "INSERT INTO managed_attachment_blobs \
             (attachment_id, owner_thread_id, owner_kind, owner_id, state, staging_expires_at, claim_message_id) \
             VALUES (?1, ?2, 'local-loopback', 'local-loopback', ?3, ?4, ?5)",
            params![id, thread, state, expires, message],
        )
        .unwrap();
    };
    insert("att-staged", "thread-a", "staged", Some("2999-01-01T00:00:00Z"), None);
    insert("att-missing-owner", "thread-b", "staged", Some("2999-01-01T00:00:00.000Z"), None);
    insert("att-expired", "thread-a", "staged", Some("2000-01-01T00:00:00.000Z"), None);
    insert("att-claimed", "thread-a", "claimed", None, Some("other-message"));
    insert("att-same", "thread-a", "claimed", None, Some("message-a"));

    let command_for = |ids: &[&str]| {
        json!({
            "type": "thread.message.assistant.complete",
            "commandId": "command-claim",
            "threadId": "thread-a",
            "messageId": "message-a",
            "attachments": ids.iter().map(|id| json!({"type":"image","id":id})).collect::<Vec<_>>()
        })
    };
    let claim_error = |ids: &[&str]| {
        let command = command_for(ids);
        validate_attachment_claim_available(&conn, command.as_object().unwrap())
            .err()
            .map(|error| error.0)
    };
    assert_eq!(
        claim_error(&["att-staged", "att-staged"]).as_deref(),
        Some("Managed attachment claim was rejected: duplicate-id.")
    );
    assert_eq!(
        claim_error(&["att-staged", "missing"]).as_deref(),
        Some("Managed attachment claim was rejected: missing.")
    );
    assert_eq!(
        claim_error(&["att-missing-owner"]).as_deref(),
        Some("Managed attachment claim was rejected: owner-mismatch.")
    );
    assert_eq!(
        claim_error(&["att-expired"]).as_deref(),
        Some("Managed attachment claim was rejected: expired.")
    );
    assert_eq!(
        claim_error(&["att-claimed"]).as_deref(),
        Some("Managed attachment claim was rejected: already-claimed.")
    );
    assert_eq!(claim_error(&["att-staged", "att-same"]), None);

    let command = command_for(&["att-staged", "att-same"]);
    claim_attachments_for_accepted_command(&conn, command.as_object().unwrap()).unwrap();
    let row: (String, String, String, Option<String>) = conn
        .query_row(
            "SELECT state, claim_command_id, claim_message_id, staging_expires_at \
             FROM managed_attachment_blobs WHERE attachment_id = 'att-staged'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        (
            "claimed".to_string(),
            "command-claim".to_string(),
            "message-a".to_string(),
            None
        )
    );
    claim_attachments_for_accepted_command(&conn, command.as_object().unwrap()).unwrap();
}

#[test]
fn managed_attachment_claims_follow_the_dispatch_principal() {
    use crate::attachments_http::{with_principal, ManagedAttachmentPrincipal};
    let conn = Connection::open_in_memory().unwrap();
    crate::attachments_http::ensure_managed_schema(&conn);
    let id = "att_v2_0123456789abcdef0123456789abcdef";
    conn.execute(
        "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, created_at, updated_at) VALUES (?1,'thread-a','session','session-a','image','a.png','image/png',4,4,'x',?2,'staged','2999-01-01T00:00:00Z','now','now')",
        params![id, format!("objects/01/{id}.png")],
    )
    .unwrap();
    let command = json!({
        "type": "thread.turn.start",
        "commandId": "cmd-principal",
        "threadId": "thread-a",
        "message": {
            "messageId": "message-a",
            "text": "inspect",
            "attachments": [{"type": "image", "id": id}]
        }
    });
    let command = command.as_object().unwrap();
    with_principal(ManagedAttachmentPrincipal::session("session-b"), || {
        assert_eq!(
            normalize_command_attachments(&conn, command, "thread-a")
                .unwrap_err()
                .0,
            format!(
                "Managed attachment {id} is unavailable, expired, or owned by another session/thread."
            )
        );
        assert_eq!(
            validate_attachment_claim_available(&conn, command)
                .unwrap_err()
                .0,
            "Managed attachment claim was rejected: owner-mismatch."
        );
        assert_eq!(
            claim_attachments_for_accepted_command(&conn, command)
                .unwrap_err()
                .0,
            "Managed attachment claim was rejected: owner-mismatch."
        );
    });
    with_principal(ManagedAttachmentPrincipal::local_loopback(), || {
        assert_eq!(
            validate_attachment_claim_available(&conn, command)
                .unwrap_err()
                .0,
            "Managed attachment claim was rejected: owner-mismatch."
        );
    });
    with_principal(ManagedAttachmentPrincipal::session("session-a"), || {
        assert!(normalize_command_attachments(&conn, command, "thread-a")
            .unwrap()
            .is_some());
        validate_attachment_claim_available(&conn, command).unwrap();
        claim_attachments_for_accepted_command(&conn, command).unwrap();
    });
    let claimed: (String, String, String) = conn
        .query_row(
            "SELECT state, owner_kind, owner_id FROM managed_attachment_blobs WHERE attachment_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        claimed,
        ("claimed".into(), "session".into(), "session-a".into())
    );
    with_principal(ManagedAttachmentPrincipal::session("session-b"), || {
        assert!(validate_accepted_attachment_retry(&conn, command).is_err());
    });
    with_principal(ManagedAttachmentPrincipal::session("session-a"), || {
        validate_accepted_attachment_retry(&conn, command).unwrap();
    });
}

#[test]
fn command_attachment_normalization_uses_owned_blob_metadata() {
    let conn = Connection::open_in_memory().unwrap();
    crate::attachments_http::ensure_managed_schema(&conn);
    let sha = "0".repeat(64);
    let insert = |id: &str, thread: &str, kind: &str, name: &str, mime: &str, state: &str, expires: Option<&str>, message: Option<&str>| {
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, claim_command_id, claim_message_id, claimed_at, created_at, updated_at) VALUES (?1,?2,'local-loopback','local-loopback',?3,?4,?5,4,4,?6,?7,?8,?9,?10,?11,?12,'now','now')",
            params![
                id,
                thread,
                kind,
                name,
                mime,
                sha,
                format!("objects/aa/{id}.bin"),
                state,
                expires,
                if state == "claimed" { Some("command-a") } else { None },
                if state == "claimed" { message } else { None },
                if state == "claimed" { Some("now") } else { None },
            ],
        )
        .unwrap();
    };
    insert(
        "att_v2_img",
        "thread-a",
        "image",
        "server-image.png",
        "image/png",
        "staged",
        Some("2999-01-01T00:00:00.000Z"),
        None,
    );
    insert(
        "att_v2_file",
        "thread-a",
        "file",
        "server-notes.txt",
        "text/plain",
        "staged",
        Some("2999-01-01T00:00:00.000Z"),
        None,
    );
    insert(
        "att_v2_claimed",
        "thread-a",
        "image",
        "already.png",
        "image/png",
        "claimed",
        None,
        Some("message-other"),
    );

    let turn_start = json!({
        "type": "thread.turn.start",
        "threadId": "thread-a",
        "message": {
            "messageId": "message-a",
            "attachments": [
                {"type": "assistant-selection", "id": "keep", "assistantMessageId": "assistant-a", "text": "selection"},
                {"type": "image", "id": "att_v2_img", "name": "client.png", "mimeType": "image/jpeg", "sizeBytes": 999, "sourcePath": "/client/path.png"},
                {"type": "file", "id": "att_v2_file", "name": "client.txt", "mimeType": "application/octet-stream", "sizeBytes": 1}
            ]
        }
    });
    let normalized = normalize_command_attachments(
        &conn,
        turn_start.as_object().unwrap(),
        "thread-a",
    )
    .unwrap()
    .unwrap();
    let items = normalized.as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["type"], "assistant-selection");
    assert_eq!(items[0]["id"], "keep");
    assert_eq!(items[1]["name"], "server-image.png");
    assert_eq!(items[1]["mimeType"], "image/png");
    assert_eq!(items[1]["sizeBytes"], 4);
    assert!(items[1].get("sourcePath").is_none());
    assert_eq!(items[2]["type"], "file");
    assert_eq!(items[2]["name"], "server-notes.txt");
    assert_eq!(items[2]["mimeType"], "text/plain");
    assert_eq!(items[2]["sizeBytes"], 4);

    let assistant_complete = json!({
        "type": "thread.message.assistant.complete",
        "threadId": "thread-a",
        "messageId": "message-a",
        "attachments": [
            {"type": "assistant-selection", "id": "drop", "assistantMessageId": "assistant-a", "text": "selection"},
            {"type": "image", "id": "att_v2_img", "name": "client.png", "mimeType": "image/jpeg", "sizeBytes": 999, "sourcePath": "./first image.png"},
            {"type": "image", "id": "att_v2_claimed"}
        ]
    });
    let normalized = normalize_command_attachments(
        &conn,
        assistant_complete.as_object().unwrap(),
        "thread-a",
    )
    .unwrap()
    .unwrap();
    let items = normalized.as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["type"], "image");
    assert_eq!(items[0]["name"], "server-image.png");
    assert_eq!(items[0]["sourcePath"], "./first image.png");
    assert_eq!(items[1]["id"], "att_v2_claimed");

    let assistant_file = json!({
        "type": "thread.message.assistant.complete",
        "threadId": "thread-a",
        "messageId": "message-a",
        "attachments": [{"type": "file", "id": "att_v2_file"}]
    });
    assert_eq!(
        normalize_command_attachments(
            &conn,
            assistant_file.as_object().unwrap(),
            "thread-a"
        )
        .unwrap_err()
        .0,
        "Managed attachment att_v2_file has unsupported kind 'file'."
    );

    let missing = json!({
        "type": "thread.turn.start",
        "threadId": "thread-a",
        "message": {
            "messageId": "message-a",
            "attachments": [{"type": "image", "id": "att_v2_missing"}]
        }
    });
    assert_eq!(
        normalize_command_attachments(&conn, missing.as_object().unwrap(), "thread-a")
            .unwrap_err()
            .0,
        "Managed attachment att_v2_missing is unavailable, expired, or owned by another session/thread."
    );
    assert_eq!(
        normalize_command_attachments(&conn, turn_start.as_object().unwrap(), "thread-b")
            .unwrap_err()
            .0,
        "Managed attachment att_v2_img is unavailable, expired, or owned by another session/thread."
    );
}
