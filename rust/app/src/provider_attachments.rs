//! Shared conversion of persisted chat attachments into provider-native prompt
//! inputs. Resolution mirrors upstream providerAttachmentPaths.ts: managed
//! `att_v2_*` attachments resolve only through their claimed lifecycle row and
//! must belong to the exact thread and message being dispatched; legacy ids
//! retain the flat `<id><ext>` layout computed from type/mime/name. Untrusted
//! `relativePath` metadata is never trusted for provider reads.

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::attachments_http::{
    ensure_managed_schema, inferred_attachment_extension, is_managed_attachment_id,
};
use crate::orchestration_engine::open_state_rw;
use crate::todo::{WsErr, state_dir};

/// Server-only marker carrying the path resolved once at the dispatch
/// boundary, the Rust equivalent of upstream's non-enumerable storage marker.
const RESOLVED_PATH_KEY: &str = "__synara_provider_storage_path";

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("PROVIDER"))
}

fn unavailable_attachment(id: &str) -> WsErr {
    err(format!(
        "Attachment '{id}' is unavailable for this message. Reattach the file and retry."
    ))
}

fn attachments_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(state_dir()).join("attachments")
}

fn normalize_relative_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            other => {
                if other.contains(':') {
                    return None;
                }
                parts.push(other);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

pub(crate) fn resolve_relative_within_root(
    root: &std::path::Path,
    relative_path: &str,
) -> Option<std::path::PathBuf> {
    let normalized = normalize_relative_path(relative_path)?;
    let candidate = root.join(&normalized);
    let root_real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let candidate_real = candidate.canonicalize().ok()?;
    if candidate_real.starts_with(&root_real) {
        Some(candidate_real)
    } else {
        None
    }
}

pub(crate) fn legacy_attachment_path(
    root: &std::path::Path,
    attachment: &Value,
) -> Option<std::path::PathBuf> {
    let id = attachment.get("id").and_then(Value::as_str)?;
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || id.contains('.')
        || id.contains('\0')
    {
        return None;
    }
    let kind = attachment.get("type").and_then(Value::as_str).unwrap_or("");
    let mime = attachment
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = attachment.get("name").and_then(Value::as_str).unwrap_or("");
    let extension = inferred_attachment_extension(kind, mime, name);
    let candidate = root.join(format!("{id}{extension}"));
    let root_real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let real = candidate.canonicalize().unwrap_or(candidate);
    if real.starts_with(&root_real) {
        Some(real)
    } else {
        None
    }
}

pub fn resolve_attachment_path(attachment: &Value) -> Option<std::path::PathBuf> {
    if let Some(resolved) = attachment.get(RESOLVED_PATH_KEY).and_then(Value::as_str) {
        return Some(std::path::PathBuf::from(resolved));
    }
    let id = attachment.get("id").and_then(Value::as_str)?;
    // Managed attachments require the claim/thread/message check performed at
    // dispatch; an unresolved raw attachment fails closed here.
    if is_managed_attachment_id(id) {
        return None;
    }
    legacy_attachment_path(&attachments_dir(), attachment)
}

struct ClaimedBlobRow {
    owner_thread_id: String,
    kind: String,
    original_name: String,
    mime_type: String,
    size_bytes: Option<i64>,
    relative_path: String,
    claim_message_id: Option<String>,
}

fn lookup_claimed_attachment(
    conn: &rusqlite::Connection,
    attachment_id: &str,
) -> Option<ClaimedBlobRow> {
    conn.query_row(
        "SELECT owner_thread_id, kind, original_name, mime_type, size_bytes, relative_path, claim_message_id \
         FROM managed_attachment_blobs WHERE attachment_id=?1 AND state='claimed'",
        params![attachment_id],
        |row| {
            Ok(ClaimedBlobRow {
                owner_thread_id: row.get(0)?,
                kind: row.get(1)?,
                original_name: row.get(2)?,
                mime_type: row.get(3)?,
                size_bytes: row.get(4)?,
                relative_path: row.get(5)?,
                claim_message_id: row.get(6)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

pub(crate) fn resolve_provider_dispatch_attachments(
    conn: &rusqlite::Connection,
    attachments_dir: &std::path::Path,
    thread_id: &str,
    message_id: &str,
    attachments: &[Value],
) -> Result<Vec<Value>, WsErr> {
    let mut resolved = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let kind = attachment.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "image" && kind != "file" {
            resolved.push(attachment.clone());
            continue;
        }
        // A path resolved once at the dispatch boundary is authoritative, the
        // Rust equivalent of upstream's non-enumerable storage marker.
        if let Some(marked) = attachment.get(RESOLVED_PATH_KEY).and_then(Value::as_str) {
            if !marked.is_empty() && std::path::Path::new(marked).is_file() {
                resolved.push(attachment.clone());
                continue;
            }
            let id = attachment.get("id").and_then(Value::as_str).unwrap_or("");
            return Err(unavailable_attachment(id));
        }
        let id = attachment.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(unavailable_attachment(id));
        }
        if is_managed_attachment_id(id) {
            let Some(blob) = lookup_claimed_attachment(conn, id) else {
                return Err(unavailable_attachment(id));
            };
            let authorized = blob.owner_thread_id == thread_id
                && blob.claim_message_id.as_deref() == Some(message_id)
                && blob.kind == kind
                && (blob.kind == "image" || blob.kind == "file")
                && blob.size_bytes.is_some();
            if !authorized {
                return Err(unavailable_attachment(id));
            }
            let Some(path) = resolve_relative_within_root(attachments_dir, &blob.relative_path)
            else {
                return Err(unavailable_attachment(id));
            };
            if !path.is_file() {
                return Err(unavailable_attachment(id));
            }
            let mut object = serde_json::Map::new();
            object.insert("type".into(), json!(blob.kind));
            object.insert("id".into(), json!(id));
            object.insert("name".into(), json!(blob.original_name));
            object.insert("mimeType".into(), json!(blob.mime_type));
            object.insert("sizeBytes".into(), json!(blob.size_bytes.unwrap_or(0)));
            object.insert(
                RESOLVED_PATH_KEY.to_string(),
                json!(path.to_string_lossy()),
            );
            resolved.push(Value::Object(object));
        } else {
            let Some(path) = legacy_attachment_path(attachments_dir, attachment) else {
                return Err(unavailable_attachment(id));
            };
            if !path.is_file() {
                return Err(unavailable_attachment(id));
            }
            let mut object = serde_json::Map::new();
            object.insert("type".into(), json!(kind));
            object.insert("id".into(), json!(id));
            object.insert(
                "name".into(),
                json!(attachment
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("attachment")),
            );
            object.insert(
                "mimeType".into(),
                json!(attachment
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream")),
            );
            if let Some(size) = attachment.get("sizeBytes").and_then(Value::as_i64) {
                object.insert("sizeBytes".into(), json!(size));
            }
            object.insert(
                RESOLVED_PATH_KEY.to_string(),
                json!(path.to_string_lossy()),
            );
            resolved.push(Value::Object(object));
        }
    }
    Ok(resolved)
}

pub fn message_attachments(thread_id: &str, message_id: &str) -> Result<Vec<Value>, WsErr> {
    let conn = open_state_rw()?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT attachments_json FROM projection_thread_messages WHERE thread_id=?1 AND message_id=?2",
            params![thread_id, message_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let attachments = raw
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    if attachments.is_empty() {
        return Ok(Vec::new());
    }
    ensure_managed_schema(&conn);
    resolve_provider_dispatch_attachments(
        &conn,
        &attachments_dir(),
        thread_id,
        message_id,
        &attachments,
    )
}

fn format_bytes(bytes: i64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} kB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

fn quote_prompt_value(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Mirror upstream's `<attached_files>` block. Image attachments are included
/// as disk-backed files too unless the caller filters them, because providers
/// can still inspect them with tools even when they also receive native image
/// input.
pub fn append_file_attachments_prompt_block(
    text: &str,
    attachments: &[Value],
    include_images: bool,
) -> String {
    let mut lines = Vec::new();
    for attachment in attachments {
        let kind = attachment.get("type").and_then(Value::as_str).unwrap_or("");
        if kind != "file" && !(include_images && kind == "image") {
            continue;
        }
        let Some(path) = resolve_attachment_path(attachment) else {
            continue;
        };
        if !path.is_file() {
            continue;
        }
        let name = attachment
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("attachment");
        let mime = attachment
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        let size = attachment
            .get("sizeBytes")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        lines.push(format!(
            "- {} - {} - {} - {}",
            quote_prompt_value(name),
            mime,
            format_bytes(size),
            path.display()
        ));
    }
    if lines.is_empty() {
        return text.to_string();
    }
    let block = format!(
        "<attached_files>\nThe user attached the following file(s), saved on disk. Read/extract them with your tools as needed; do not assume their contents.\n{}\n</attached_files>",
        lines.join("\n")
    );
    if text.is_empty() {
        block
    } else {
        format!("{text}\n\n{block}")
    }
}

fn file_url(path: &std::path::Path) -> String {
    let mut out = "file://".to_string();
    for byte in path.to_string_lossy().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// OpenCode native file parts for image attachments. Regular files stay in
/// the prompt block so the model chooses when to read them; images are also
/// native inputs because OpenCode can consume them directly.
pub fn opencode_image_file_parts(attachments: &[Value]) -> Vec<Value> {
    attachments
        .iter()
        .filter(|attachment| attachment.get("type").and_then(Value::as_str) == Some("image"))
        .filter_map(|attachment| {
            let path = resolve_attachment_path(attachment)?;
            if !path.is_file() {
                return None;
            }
            Some(json!({
                "uri": file_url(&path),
                "name": attachment.get("name").and_then(Value::as_str).unwrap_or("image"),
                "mime": attachment.get("mimeType").and_then(Value::as_str).unwrap_or("image/png"),
                "filename": attachment.get("name").and_then(Value::as_str).unwrap_or("image"),
                "url": file_url(&path),
            }))
        })
        .collect()
}

pub fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn image_blocks(attachments: &[Value]) -> Result<Vec<Value>, WsErr> {
    let mut images = Vec::new();
    for attachment in attachments {
        if attachment.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let id = attachment
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let path = resolve_attachment_path(attachment)
            .ok_or_else(|| err(format!("Invalid attachment id '{id}'.")))?;
        let bytes = std::fs::read(&path)
            .map_err(|e| err(format!("Failed to read attachment '{id}': {e}")))?;
        images.push(json!({
            "type": "image",
            "data": base64_encode(&bytes),
            "mimeType": attachment.get("mimeType").and_then(Value::as_str).unwrap_or("image/png"),
        }));
    }
    Ok(images)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "synara-provider-attachments-{label}-{}-{}",
            std::process::id(),
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn insert_blob(
        conn: &rusqlite::Connection,
        id: &str,
        thread_id: &str,
        message_id: &str,
        kind: &str,
        relative_path: &str,
        size_bytes: i64,
        state: &str,
    ) {
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, claim_message_id, created_at, updated_at) VALUES (?1,?2,'local-loopback','local-loopback',?3,'managed-name.png','image/png',?4,?4,?5,?6,?7,?8,?9,'now','now')",
            params![
                id,
                thread_id,
                kind,
                size_bytes,
                "0".repeat(64),
                relative_path,
                state,
                if state == "staged" { Some("2999-01-01T00:00:00Z") } else { None },
                if state == "claimed" { Some(message_id) } else { None },
            ],
        )
        .unwrap();
    }

    #[test]
    fn claimed_managed_attachment_resolves_through_owned_blob_path() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let root = test_root("managed");
        let id = "att_v2_0123456789abcdef0123456789abcdef";
        let relative = format!("objects/01/{id}.png");
        let storage_path = root.join(&relative);
        std::fs::create_dir_all(storage_path.parent().unwrap()).unwrap();
        std::fs::write(&storage_path, "data").unwrap();
        let storage_path = storage_path.canonicalize().unwrap();
        std::fs::write(root.join("evil.png"), "evil").unwrap();
        insert_blob(&conn, id, "thread-1", "message-1", "image", &relative, 4, "claimed");

        let attachment = json!({
            "type": "image",
            "id": id,
            "name": "client-name.png",
            "mimeType": "image/png",
            "sizeBytes": 4,
            "relativePath": "evil.png",
        });
        let resolved = resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[attachment],
        )
        .expect("resolved");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0]["name"], "managed-name.png");
        assert_eq!(resolved[0]["mimeType"], "image/png");
        assert_eq!(resolved[0]["sizeBytes"], 4);
        assert_eq!(resolve_attachment_path(&resolved[0]).as_deref(), Some(storage_path.as_path()));
        let prompt = append_file_attachments_prompt_block("", &resolved, true);
        assert!(prompt.contains(&storage_path.display().to_string()));
        assert!(!prompt.contains("evil.png"));
        let blocks = image_blocks(&resolved).expect("blocks");
        assert_eq!(blocks[0]["data"], "ZGF0YQ==");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn managed_attachment_rejects_unowned_staged_or_missing_records() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let root = test_root("reject");
        let id = "att_v2_0123456789abcdef0123456789abcdef";
        let relative = format!("objects/01/{id}.png");
        let storage_path = root.join(&relative);
        std::fs::create_dir_all(storage_path.parent().unwrap()).unwrap();
        std::fs::write(&storage_path, "data").unwrap();

        let make = |kind: &str| {
            json!({
                "type": kind,
                "id": id,
                "name": "photo.png",
                "mimeType": "image/png",
                "sizeBytes": 4,
            })
        };
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[make("image")]
        )
        .is_err());

        insert_blob(&conn, id, "thread-1", "message-1", "image", &relative, 4, "staged");
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[make("image")]
        )
        .is_err());

        conn.execute(
            "UPDATE managed_attachment_blobs SET state='claimed', claim_message_id='message-1', staging_expires_at=NULL WHERE attachment_id=?1",
            params![id],
        )
        .unwrap();
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-2",
            "message-1",
            &[make("image")]
        )
        .is_err());
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-2",
            &[make("image")]
        )
        .is_err());
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[make("file")]
        )
        .is_err());
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[make("image")]
        )
        .is_ok());

        std::fs::remove_file(&storage_path).unwrap();
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[make("image")]
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_attachment_uses_flat_extension_layout() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let root = test_root("legacy");
        let storage_path = root.join("legacy-file-1.txt");
        std::fs::write(&storage_path, "notes").unwrap();
        let storage_path = storage_path.canonicalize().unwrap();
        let attachment = json!({
            "type": "file",
            "id": "legacy-file-1",
            "name": "notes.txt",
            "mimeType": "text/plain",
            "sizeBytes": 5,
            "relativePath": "objects/evil.txt",
        });
        let resolved = resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[attachment],
        )
        .expect("legacy resolved");
        assert_eq!(
            resolve_attachment_path(&resolved[0]).as_deref(),
            Some(storage_path.as_path())
        );

        let missing = json!({
            "type": "file",
            "id": "legacy-missing",
            "name": "missing.txt",
            "mimeType": "text/plain",
            "sizeBytes": 1,
        });
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[missing]
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unresolved_raw_managed_attachment_fails_closed() {
        let attachment = json!({
            "type": "image",
            "id": "att_v2_0123456789abcdef0123456789abcdef",
            "name": "photo.png",
            "mimeType": "image/png",
            "sizeBytes": 4,
            "relativePath": "objects/01/att_v2_0123456789abcdef0123456789abcdef.png",
        });
        assert!(resolve_attachment_path(&attachment).is_none());
    }

    #[test]
    fn marked_storage_path_is_authoritative_and_requires_regular_file() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let root = test_root("marked");
        let path = root.join("resolved.png");
        std::fs::write(&path, "data").unwrap();
        let path = path.canonicalize().unwrap();
        let attachment = json!({
            "type": "image",
            "id": "att_v2_0123456789abcdef0123456789abcdef",
            "name": "photo.png",
            "mimeType": "image/png",
            "sizeBytes": 4,
            RESOLVED_PATH_KEY: path.to_string_lossy(),
        });
        let resolved = resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[attachment.clone()],
        )
        .expect("marked path resolves");
        assert_eq!(resolved[0], attachment);

        std::fs::remove_file(&path).unwrap();
        assert!(resolve_provider_dispatch_attachments(
            &conn,
            &root,
            "thread-1",
            "message-1",
            &[attachment]
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
