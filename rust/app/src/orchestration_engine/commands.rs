use super::{
    Connection, Digest, Map, OptionalExtension, Sha256, Value, WsErr, err, iso_now_ms, json,
    open_state_rw, params, s,
};

pub(super) const ORCHESTRATION_COMMAND_FINGERPRINT_VERSION: i64 = 1;

pub(super) fn require_command_id(command: &Map<String, Value>) -> Result<&str, WsErr> {
    command
        .get("commandId")
        .and_then(Value::as_str)
        .ok_or_else(|| err("missing commandId"))
}

fn canonical_json_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                value.to_string()
            } else if let Some(value) = value.as_u64() {
                value.to_string()
            } else if let Some(value) = value.as_f64() {
                if value == 0.0 {
                    "0".to_string()
                } else if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
                    format!("{value:.0}")
                } else {
                    value.to_string()
                }
            } else {
                value.to_string()
            }
        }
        Value::String(value) => serde_json::to_string(value).unwrap_or_else(|_| "null".into()),
        Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(canonical_json_string)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            let entries = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| "null".into()),
                        canonical_json_string(&object[key])
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            format!("{{{entries}}}")
        }
    }
}

fn command_fingerprint_intent(command: &Map<String, Value>) -> Map<String, Value> {
    let mut intent = command.clone();
    intent.remove("commandId");
    if intent.get("type").and_then(Value::as_str) != Some("thread.turn.start") {
        return intent;
    }
    let Some(message) = intent.get("message").and_then(Value::as_object).cloned() else {
        return intent;
    };
    let Some(attachments) = message.get("attachments").and_then(Value::as_array) else {
        return intent;
    };
    let normalized_attachments = attachments
        .iter()
        .map(|attachment| {
            let Some(object) = attachment.as_object() else {
                return Value::Null;
            };
            match object.get("type").and_then(Value::as_str) {
                Some("assistant-selection") => json!({
                    "type": "assistant-selection",
                    "assistantMessageId": object.get("assistantMessageId").cloned().unwrap_or(Value::Null),
                    "text": object.get("text").cloned().unwrap_or(Value::Null),
                }),
                Some("image") | Some("file") => json!({
                    "type": object.get("type").cloned().unwrap_or(Value::Null),
                    "id": object.get("id").cloned().unwrap_or(Value::Null),
                }),
                _ => Value::Null,
            }
        })
        .collect();
    let mut normalized_message = message;
    normalized_message.insert(
        "attachments".to_string(),
        Value::Array(normalized_attachments),
    );
    intent.insert("message".to_string(), Value::Object(normalized_message));
    intent
}

pub(crate) fn fingerprint_orchestration_command(command: &Map<String, Value>) -> (i64, String) {
    let canonical = canonical_json_string(&json!({
        "version": ORCHESTRATION_COMMAND_FINGERPRINT_VERSION,
        "command": Value::Object(command_fingerprint_intent(command)),
    }));
    (
        ORCHESTRATION_COMMAND_FINGERPRINT_VERSION,
        format!("{:x}", Sha256::digest(canonical.as_bytes())),
    )
}

fn command_attachment_claim(command: &Map<String, Value>) -> Option<(Vec<String>, String, String)> {
    let command_type = command.get("type").and_then(Value::as_str)?;
    let thread_id = command.get("threadId").and_then(Value::as_str)?.to_string();
    let (attachments, message_id) = if command_type == "thread.turn.start" {
        let message = command.get("message").and_then(Value::as_object)?;
        (
            message.get("attachments").and_then(Value::as_array)?,
            message
                .get("messageId")
                .and_then(Value::as_str)?
                .to_string(),
        )
    } else if (command_type == "thread.message.assistant.complete"
        || command_type == "thread.message.assistant.delta")
        && command.get("attachments").is_some()
    {
        (
            command.get("attachments").and_then(Value::as_array)?,
            command
                .get("messageId")
                .and_then(Value::as_str)?
                .to_string(),
        )
    } else {
        return None;
    };
    let mut requested_ids: Vec<String> = attachments
        .iter()
        .filter_map(|attachment| {
            let object = attachment.as_object()?;
            let kind = object.get("type").and_then(Value::as_str)?;
            if kind != "image" && kind != "file" {
                return None;
            }
            object.get("id").and_then(Value::as_str).map(str::to_string)
        })
        .collect();
    requested_ids.sort();
    Some((requested_ids, thread_id, message_id))
}

/// Resolve managed attachments from their owned lifecycle row before command
/// acceptance, mirroring upstream OrchestrationEngine's pre-commit
/// normalization: server metadata is authoritative, assistant completion
/// accepts images only and keeps the client source path, and unsupported or
/// unavailable rows reject before any claim transition.
pub(super) fn normalize_command_attachments(
    conn: &Connection,
    command: &Map<String, Value>,
    thread_id: &str,
) -> Result<Option<Value>, WsErr> {
    let command_type = s(command, "type").unwrap_or_default();
    let attachments: &[Value] = if command_type == "thread.turn.start" {
        let Some(message) = command.get("message").and_then(Value::as_object) else {
            return Ok(None);
        };
        let Some(attachments) = message.get("attachments").and_then(Value::as_array) else {
            return Ok(None);
        };
        attachments
    } else if command_type == "thread.message.assistant.complete"
        || command_type == "thread.message.assistant.delta"
    {
        let Some(attachments) = command.get("attachments").and_then(Value::as_array) else {
            return Ok(None);
        };
        attachments
    } else {
        return Ok(None);
    };
    if attachments.is_empty() {
        return Ok(Some(Value::Array(Vec::new())));
    }
    crate::attachments_http::ensure_managed_schema(conn);
    let principal = crate::attachments_http::current_principal();
    let now = iso_now_ms();
    let mut normalized = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let kind = attachment.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "assistant-selection" || (kind != "image" && kind != "file") {
            normalized.push(attachment.clone());
            continue;
        }
        let id = attachment.get("id").and_then(Value::as_str).unwrap_or("");
        let Some(blob) = crate::attachments_http::find_server_owned(
            conn,
            id,
            thread_id,
            principal.owner_kind(),
            principal.owner_id(),
            &now,
        ) else {
            return Err(err(format!(
                "Managed attachment {id} is unavailable, expired, or owned by another session/thread."
            )));
        };
        if (blob.kind != "image" && blob.kind != "file")
            || (command_type != "thread.turn.start" && blob.kind != "image")
        {
            return Err(err(format!(
                "Managed attachment {id} has unsupported kind '{}'.",
                blob.kind
            )));
        }
        let mut object = Map::new();
        object.insert("type".into(), json!(blob.kind));
        object.insert("id".into(), json!(id));
        object.insert("name".into(), json!(blob.original_name));
        object.insert("mimeType".into(), json!(blob.mime_type));
        object.insert("sizeBytes".into(), json!(blob.size_bytes.unwrap_or(0)));
        if command_type != "thread.turn.start" && kind == "image" {
            if let Some(source_path) = attachment.get("sourcePath") {
                object.insert("sourcePath".into(), source_path.clone());
            }
        }
        normalized.push(Value::Object(object));
    }
    if command_type != "thread.turn.start" {
        normalized.retain(|item| item.get("type").and_then(Value::as_str) == Some("image"));
    }
    Ok(Some(Value::Array(normalized)))
}

fn validate_accepted_attachment_retry(
    conn: &Connection,
    command: &Map<String, Value>,
) -> Result<(), WsErr> {
    let Some((requested_ids, thread_id, message_id)) = command_attachment_claim(command) else {
        return Ok(());
    };
    let principal = crate::attachments_http::current_principal();
    let mut exact_identity = true;
    let mut claimed_count = 0usize;
    if requested_ids.is_empty() {
        exact_identity = true;
    }
    for attachment_id in &requested_ids {
        let claimed: Option<(String, String, String, Option<String>)> = conn
            .query_row(
                "SELECT owner_thread_id, owner_kind, owner_id, claim_message_id \
                 FROM managed_attachment_blobs WHERE attachment_id = ?1 AND state = 'claimed'",
                params![attachment_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|e| err(format!("read managed attachment claim: {e}")))?;
        let Some((owner_thread_id, owner_kind, owner_id, claim_message_id)) = claimed else {
            exact_identity = false;
            continue;
        };
        claimed_count += 1;
        if owner_thread_id != thread_id
            || owner_kind != principal.owner_kind()
            || owner_id != principal.owner_id()
            || claim_message_id.as_deref() != Some(message_id.as_str())
        {
            exact_identity = false;
        }
    }
    if !exact_identity || claimed_count != requested_ids.len() {
        return Err(err(
            "The command ID was already accepted with a different managed attachment set or owner.",
        ));
    }
    Ok(())
}

fn attachment_claim_invariant(reason: &str) -> WsErr {
    err(format!("Managed attachment claim was rejected: {reason}."))
}

fn iso_timestamp_millis(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn iso_timestamp_gt(left: &str, right: &str) -> bool {
    match (iso_timestamp_millis(left), iso_timestamp_millis(right)) {
        (Some(left), Some(right)) => left > right,
        _ => left > right,
    }
}

fn iso_timestamp_lte(left: &str, right: &str) -> bool {
    match (iso_timestamp_millis(left), iso_timestamp_millis(right)) {
        (Some(left), Some(right)) => left <= right,
        _ => left <= right,
    }
}

fn attachment_placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|index| format!("?{index}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn classify_attachment_claim_rejection(
    conn: &Connection,
    attachment_ids: &[String],
    owner_thread_id: &str,
    now: &str,
) -> Result<&'static str, WsErr> {
    let placeholders = attachment_placeholders(1, attachment_ids.len());
    let sql = format!(
        "SELECT owner_thread_id, owner_kind, owner_id, state, staging_expires_at \
         FROM managed_attachment_blobs WHERE attachment_id IN ({placeholders})"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| err(format!("read managed attachment claim: {e}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(attachment_ids.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|e| err(format!("read managed attachment claim: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err(format!("read managed attachment claim: {e}")))?;
    if rows.len() != attachment_ids.len() {
        return Ok("missing");
    }
    let principal = crate::attachments_http::current_principal();
    if rows.iter().any(|(thread, kind, owner, _, _)| {
        thread != owner_thread_id || kind != principal.owner_kind() || owner != principal.owner_id()
    }) {
        return Ok("owner-mismatch");
    }
    if rows.iter().any(|(_, _, _, state, expires)| {
        state == "staged"
            && expires
                .as_deref()
                .is_none_or(|value| iso_timestamp_lte(value, now))
    }) {
        return Ok("expired");
    }
    Ok("already-claimed")
}

pub(super) fn validate_attachment_claim_available(
    conn: &Connection,
    command: &Map<String, Value>,
) -> Result<(), WsErr> {
    let Some((attachment_ids, thread_id, message_id)) = command_attachment_claim(command) else {
        return Ok(());
    };
    if attachment_ids.is_empty() {
        return Ok(());
    }
    if attachment_ids
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        != attachment_ids.len()
    {
        return Err(attachment_claim_invariant("duplicate-id"));
    }
    let now = iso_now_ms();
    let placeholders = attachment_placeholders(1, attachment_ids.len());
    let sql = format!(
        "SELECT owner_thread_id, owner_kind, owner_id, state, staging_expires_at, claim_message_id \
         FROM managed_attachment_blobs WHERE attachment_id IN ({placeholders})"
    );
    let mut statement = conn
        .prepare(&sql)
        .map_err(|e| err(format!("read managed attachment claim: {e}")))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(attachment_ids.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })
        .map_err(|e| err(format!("read managed attachment claim: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| err(format!("read managed attachment claim: {e}")))?;
    if rows.len() != attachment_ids.len() {
        return Err(attachment_claim_invariant("missing"));
    }
    let principal = crate::attachments_http::current_principal();
    if rows.iter().any(|(thread, kind, owner, _, _, _)| {
        thread != &thread_id || kind != principal.owner_kind() || owner != principal.owner_id()
    }) {
        return Err(attachment_claim_invariant("owner-mismatch"));
    }
    for (_, _, _, state, expires, claim_message_id) in rows {
        let eligible = (state == "staged"
            && expires
                .as_deref()
                .is_some_and(|value| iso_timestamp_gt(value, now.as_str())))
            || (state == "claimed" && claim_message_id.as_deref() == Some(message_id.as_str()));
        if !eligible {
            let reason = if state == "staged"
                && expires
                    .as_deref()
                    .is_none_or(|value| iso_timestamp_lte(value, now.as_str()))
            {
                "expired"
            } else {
                "already-claimed"
            };
            return Err(attachment_claim_invariant(reason));
        }
    }
    Ok(())
}

pub(super) fn reject_attachment_invariant_with_receipt(
    conn: &Connection,
    command: &Map<String, Value>,
    error: WsErr,
) -> WsErr {
    insert_invariant_rejected_receipt(conn, command, &error.0);
    error
}

pub(super) fn claim_attachments_for_accepted_command(
    conn: &Connection,
    command: &Map<String, Value>,
) -> Result<(), WsErr> {
    let Some((attachment_ids, thread_id, message_id)) = command_attachment_claim(command) else {
        return Ok(());
    };
    if attachment_ids.is_empty() {
        return Ok(());
    }
    if attachment_ids
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        != attachment_ids.len()
    {
        return Err(attachment_claim_invariant("duplicate-id"));
    }
    let command_id = s(command, "commandId").unwrap_or_default();
    let now = iso_now_ms();
    let count = attachment_ids.len();
    let first_ids_start = 5usize;
    let owner_thread_index = first_ids_start + count;
    let owner_kind_index = owner_thread_index + 1;
    let owner_id_index = owner_kind_index + 1;
    let now_index = owner_id_index + 1;
    let message_index = now_index + 1;
    let second_ids_start = message_index + 1;
    let second_owner_thread_index = second_ids_start + count;
    let second_owner_kind_index = second_owner_thread_index + 1;
    let second_owner_id_index = second_owner_kind_index + 1;
    let second_now_index = second_owner_id_index + 1;
    let second_message_index = second_now_index + 1;
    let count_index = second_message_index + 1;
    let sql = format!(
        "UPDATE managed_attachment_blobs \
         SET state = 'claimed', \
             claim_command_id = COALESCE(claim_command_id, ?1), \
             claim_message_id = ?2, \
             claimed_at = COALESCE(claimed_at, ?3), \
             staging_expires_at = NULL, \
             updated_at = ?4 \
         WHERE attachment_id IN ({first_ids}) \
           AND owner_thread_id = ?{owner_thread_index} \
           AND owner_kind = ?{owner_kind_index} \
           AND owner_id = ?{owner_id_index} \
           AND ( \
             (state = 'staged' AND julianday(staging_expires_at) > julianday(?{now_index})) \
             OR (state = 'claimed' AND claim_message_id = ?{message_index}) \
           ) \
           AND ( \
             SELECT COUNT(*) FROM managed_attachment_blobs AS eligible \
             WHERE eligible.attachment_id IN ({second_ids}) \
               AND eligible.owner_thread_id = ?{second_owner_thread_index} \
               AND eligible.owner_kind = ?{second_owner_kind_index} \
               AND eligible.owner_id = ?{second_owner_id_index} \
               AND ( \
                 (eligible.state = 'staged' AND julianday(eligible.staging_expires_at) > julianday(?{second_now_index})) \
                 OR (eligible.state = 'claimed' AND eligible.claim_message_id = ?{second_message_index}) \
               ) \
           ) = ?{count_index}",
        first_ids = attachment_placeholders(first_ids_start, count),
        second_ids = attachment_placeholders(second_ids_start, count),
    );
    let principal = crate::attachments_http::current_principal();
    let mut values: Vec<rusqlite::types::Value> = vec![
        command_id.into(),
        message_id.clone().into(),
        now.clone().into(),
        now.clone().into(),
    ];
    values.extend(attachment_ids.iter().cloned().map(Into::into));
    values.push(thread_id.clone().into());
    values.push(principal.owner_kind().to_string().into());
    values.push(principal.owner_id().to_string().into());
    values.push(now.clone().into());
    values.push(message_id.clone().into());
    values.extend(attachment_ids.iter().cloned().map(Into::into));
    values.push(thread_id.clone().into());
    values.push(principal.owner_kind().to_string().into());
    values.push(principal.owner_id().to_string().into());
    values.push(now.clone().into());
    values.push(message_id.into());
    values.push((count as i64).into());
    let updated = conn
        .execute(&sql, rusqlite::params_from_iter(values))
        .map_err(|e| err(format!("claim managed attachments: {e}")))?;
    if updated == count {
        return Ok(());
    }
    let reason = classify_attachment_claim_rejection(conn, &attachment_ids, &thread_id, &now)?;
    Err(attachment_claim_invariant(reason))
}

fn command_aggregate_ref(command: &Map<String, Value>) -> (&'static str, String) {
    let command_type = s(command, "type").unwrap_or_default();
    if command_type.starts_with("space.") {
        ("space", s(command, "spaceId").unwrap_or_default())
    } else if command_type.starts_with("project.") {
        ("project", s(command, "projectId").unwrap_or_default())
    } else {
        ("thread", s(command, "threadId").unwrap_or_default())
    }
}

pub(super) fn insert_invariant_rejected_receipt(
    conn: &Connection,
    command: &Map<String, Value>,
    detail: &str,
) {
    let Some(command_id) = s(command, "commandId") else {
        return;
    };
    let (aggregate_kind, aggregate_id) = command_aggregate_ref(command);
    let snapshot_sequence: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    let (fingerprint_version, command_fingerprint) = fingerprint_orchestration_command(command);
    let _ = conn.execute(
        "INSERT INTO orchestration_command_receipts \
         (command_id, aggregate_kind, aggregate_id, accepted_at, result_sequence, status, error, \
          fingerprint_version, command_fingerprint) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'rejected', ?6, ?7, ?8)",
        params![
            command_id,
            aggregate_kind,
            aggregate_id,
            iso_now_ms(),
            snapshot_sequence,
            detail,
            fingerprint_version,
            command_fingerprint,
        ],
    );
}

pub(super) fn command_receipt_verdict(
    command: &Map<String, Value>,
) -> Result<Option<Value>, WsErr> {
    if !command.get("commandId").is_some_and(Value::is_string) {
        return Ok(None);
    }
    let conn = open_state_rw()?;
    command_receipt_verdict_on(&conn, command)
}

pub(super) fn command_receipt_verdict_on(
    conn: &Connection,
    command: &Map<String, Value>,
) -> Result<Option<Value>, WsErr> {
    let Some(command_id) = s(command, "commandId") else {
        return Ok(None);
    };
    let receipt: Option<(String, i64, Option<String>, Option<i64>, Option<String>)> = conn
        .query_row(
            "SELECT status, result_sequence, error, fingerprint_version, command_fingerprint \
             FROM orchestration_command_receipts WHERE command_id = ?1",
            params![command_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(|e| err(format!("read command receipt: {e}")))?;
    let Some((status, result_sequence, error, fingerprint_version, stored_fingerprint)) = receipt
    else {
        return Ok(None);
    };
    let (expected_version, expected_fingerprint) = fingerprint_orchestration_command(command);
    if fingerprint_version != Some(expected_version)
        || stored_fingerprint.as_deref() != Some(expected_fingerprint.as_str())
    {
        let detail = if fingerprint_version.is_none() || stored_fingerprint.is_none() {
            "The stored receipt predates verifiable command fingerprints; retry with a new command ID."
        } else {
            "The command ID is already bound to different command content."
        };
        return Err(err(detail));
    }
    if status == "accepted" {
        validate_accepted_attachment_retry(conn, command)?;
        return Ok(Some(json!({ "sequence": result_sequence })));
    }
    Err(err(error.unwrap_or_else(|| "Previously rejected.".into())))
}

#[cfg(test)]
mod command_fingerprint_tests;
