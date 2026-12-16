//! Shared conversion of persisted chat attachments into provider-native prompt
//! inputs. Resolution mirrors upstream providerAttachmentPaths.ts: managed
//! `att_v2_*` attachments resolve only through their claimed lifecycle row and
//! must belong to the exact thread and message being dispatched; legacy ids
//! retain the flat `<id><ext>` layout computed from type/mime/name. Untrusted
//! `relativePath` metadata is never trusted for provider reads.

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use crate::attachments_http::{
    current_principal, ensure_managed_schema, inferred_attachment_extension,
    is_managed_attachment_id,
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

pub(crate) fn attachments_dir() -> std::path::PathBuf {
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

const PROVIDER_SEND_TURN_MAX_ATTACHMENTS: usize = 20;
const PROVIDER_SEND_TURN_MAX_INPUT_CHARS: usize = 120_000;
/// Upstream `PROVIDER_SEND_TURN_MAX_IMAGE_BYTES`.
#[allow(dead_code)]
pub(crate) const PROVIDER_SEND_TURN_MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_LOCAL_IMAGE_REFERENCE_UNITS: usize = 4_096;
const LOCAL_IMAGE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp",
];

fn utf16_units(value: &str) -> usize {
    value.encode_utf16().count()
}

fn is_supported_local_image_path(path: &str) -> bool {
    let Some(dot) = path.rfind('.') else {
        return false;
    };
    let extension = path[dot..].to_lowercase();
    LOCAL_IMAGE_EXTENSIONS.contains(&extension.as_str())
}

fn is_windows_absolute_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.starts_with("\\\\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
}

fn has_uri_scheme(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut index = 1;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b':' {
            return true;
        }
        if !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-')) {
            return false;
        }
        index += 1;
    }
    false
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `decodeURIComponent`: percent triplets become UTF-8 bytes; malformed
/// sequences and invalid UTF-8 fail instead of producing replacement text.
fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            out.push(bytes[index]);
            index += 1;
            continue;
        }
        if index + 2 >= bytes.len() {
            return None;
        }
        let high = hex_value(bytes[index + 1])?;
        let low = hex_value(bytes[index + 2])?;
        out.push((high << 4) | low);
        index += 3;
    }
    String::from_utf8(out).ok()
}

fn strip_drive_alias(path: &str) -> &str {
    let bytes = path.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && matches!(bytes[3], b'/' | b'\\')
    {
        &path[1..]
    } else {
        path
    }
}

/// Upstream `localImageReference`: trim, accept only local file/image
/// destinations, and apply exactly one URI decode without rebasing aliases.
#[allow(dead_code)]
pub(crate) fn local_image_reference(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let source = if trimmed.starts_with("file://") {
        let url = reqwest::Url::parse(trimmed).ok()?;
        let host = url.host_str().unwrap_or("");
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return None;
        }
        let decoded = decode_uri_component(url.path())?;
        strip_drive_alias(&decoded).to_string()
    } else {
        if has_uri_scheme(trimmed) && !is_windows_absolute_path(trimmed) {
            return None;
        }
        decode_uri_component(trimmed).unwrap_or_else(|| trimmed.to_string())
    };
    if source.is_empty()
        || utf16_units(&source) > MAX_LOCAL_IMAGE_REFERENCE_UNITS
        || source.contains('\0')
        || !is_supported_local_image_path(&source)
    {
        None
    } else {
        Some(source)
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn absolute_lexical_cwd(cwd: &Path) -> Option<PathBuf> {
    let normalized = lexical_normalize(cwd);
    if normalized.is_absolute() {
        return Some(normalized);
    }
    let current = lexical_normalize(&std::env::current_dir().ok()?);
    if normalized.as_os_str().is_empty() {
        return Some(current);
    }
    Some(lexical_normalize(&current.join(&normalized)))
}

#[cfg(windows)]
fn is_windows_separator(byte: u8) -> bool {
    byte == b'/' || byte == b'\\'
}

#[cfg(windows)]
fn resolve_path_against_cwd(cwd: &Path, source: &str) -> Option<PathBuf> {
    let bytes = source.as_bytes();
    if bytes.is_empty() {
        return Some(cwd.to_path_buf());
    }
    let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if has_drive && bytes.len() >= 3 && is_windows_separator(bytes[2]) {
        return Some(lexical_normalize(Path::new(source)));
    }
    if has_drive {
        let cwd_text = cwd.as_os_str().to_string_lossy();
        let cwd_bytes = cwd_text.as_bytes();
        if cwd_bytes.len() >= 2
            && cwd_bytes[0].is_ascii_alphabetic()
            && cwd_bytes[1] == b':'
            && cwd_bytes[0].eq_ignore_ascii_case(&bytes[0])
        {
            return Some(lexical_normalize(&cwd.join(&source[2..])));
        }
        return None;
    }
    if is_windows_separator(bytes[0]) {
        if bytes.len() >= 2 && is_windows_separator(bytes[1]) {
            return Some(lexical_normalize(Path::new(source)));
        }
        if let Some(Component::Prefix(prefix)) = cwd.components().next() {
            let mut rooted = PathBuf::new();
            rooted.push(prefix.as_os_str());
            rooted.push(std::path::MAIN_SEPARATOR_STR);
            let tail = source.trim_start_matches(|c| c == '/' || c == '\\');
            if !tail.is_empty() {
                rooted.push(tail);
            }
            return Some(lexical_normalize(&rooted));
        }
        return Some(lexical_normalize(Path::new(source)));
    }
    Some(lexical_normalize(&cwd.join(source)))
}

#[cfg(not(windows))]
fn resolve_path_against_cwd(cwd: &Path, source: &str) -> Option<PathBuf> {
    if source.starts_with('/') {
        Some(lexical_normalize(Path::new(source)))
    } else {
        Some(lexical_normalize(&cwd.join(source)))
    }
}

#[cfg(windows)]
fn realpath(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    let text = canonical.to_string_lossy();
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        return Some(PathBuf::from(format!("\\\\{rest}")));
    }
    if let Some(rest) = text.strip_prefix("\\\\?\\") {
        return Some(PathBuf::from(rest));
    }
    Some(canonical)
}

#[cfg(not(windows))]
fn realpath(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

#[derive(PartialEq, Eq)]
enum PathComponentKey {
    Prefix(std::ffi::OsString),
    Root,
    Cur,
    Parent,
    Normal(std::ffi::OsString),
}

fn platform_path_case(value: &std::ffi::OsStr) -> std::ffi::OsString {
    #[cfg(windows)]
    {
        std::ffi::OsString::from(value.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        value.to_os_string()
    }
}

fn path_component_keys(path: &Path) -> Vec<PathComponentKey> {
    path.components()
        .map(|component| match component {
            Component::Prefix(prefix) => {
                PathComponentKey::Prefix(platform_path_case(prefix.as_os_str()))
            }
            Component::RootDir => PathComponentKey::Root,
            Component::CurDir => PathComponentKey::Cur,
            Component::ParentDir => PathComponentKey::Parent,
            Component::Normal(part) => PathComponentKey::Normal(platform_path_case(part)),
        })
        .collect()
}

fn is_contained_path(root: &Path, candidate: &Path) -> bool {
    let root_key = path_component_keys(root);
    if root_key.is_empty() {
        return false;
    }
    let candidate_key = path_component_keys(candidate);
    candidate_key.len() >= root_key.len() && candidate_key[..root_key.len()] == root_key[..]
}

fn lexical_relative(from: &Path, to: &Path) -> PathBuf {
    let from_components: Vec<Component<'_>> = from.components().collect();
    let to_components: Vec<Component<'_>> = to.components().collect();
    let from_keys = path_component_keys(from);
    let to_keys = path_component_keys(to);
    let common = from_keys
        .iter()
        .zip(to_keys.iter())
        .take_while(|(left, right)| left == right)
        .count();
    if common == 0 {
        return to.to_path_buf();
    }
    let mut relative = PathBuf::new();
    for _ in &from_components[common..] {
        relative.push("..");
    }
    for component in &to_components[common..] {
        match component {
            Component::Prefix(prefix) => relative.push(prefix.as_os_str()),
            Component::RootDir => relative.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => relative.push(".."),
            Component::Normal(part) => relative.push(part),
        }
    }
    relative
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(windows)]
fn file_identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    use std::os::windows::fs::MetadataExt;
    // Node compares dev/ino; stable Rust metadata exposes no file index, so
    // creation and last-write time approximate the same replacement guard.
    (metadata.creation_time(), metadata.last_write_time())
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_metadata: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Upstream `readAuthorizedFileBytes`, sufficient for assistant images: resolve
/// relative paths against `cwd`, canonicalize the candidate and authorized
/// roots, require both lexical and real containment in the same root, and
/// reject directories, missing, empty, oversized, mutated, or unreadable files.
#[allow(dead_code)]
pub(crate) fn read_authorized_file_bytes(
    source_path: &str,
    cwd: &Path,
    additional_roots: &[PathBuf],
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let real_cwd = realpath(cwd)?;
    let mut roots = Vec::with_capacity(additional_roots.len() + 1);
    roots.push(real_cwd);
    for root in additional_roots {
        if let Some(real_root) = realpath(root) {
            if !roots.contains(&real_root) {
                roots.push(real_root);
            }
        }
    }
    read_authorized_file_bytes_against_roots(source_path, cwd, &roots, max_bytes)
}

fn read_authorized_file_bytes_against_roots(
    source_path: &str,
    cwd: &Path,
    roots: &[PathBuf],
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let real_cwd = realpath(cwd)?;
    let absolute_cwd = absolute_lexical_cwd(cwd)?;
    let requested = resolve_path_against_cwd(&absolute_cwd, source_path)?;
    let canonical_cwd_alias = {
        let relative = lexical_relative(&absolute_cwd, &requested);
        if relative.as_os_str().is_empty() {
            real_cwd.clone()
        } else if relative.is_absolute() {
            lexical_normalize(&relative)
        } else {
            lexical_normalize(&real_cwd.join(&relative))
        }
    };
    let real_source = realpath(&requested)?;
    let authorized = roots.iter().any(|root| {
        (is_contained_path(root, &requested) || is_contained_path(root, &canonical_cwd_alias))
            && is_contained_path(root, &real_source)
    });
    if !authorized {
        return None;
    }
    let before = std::fs::metadata(&real_source).ok()?;
    if !before.is_file() || before.len() == 0 || before.len() > max_bytes {
        return None;
    }
    let before_size = before.len();
    let expected_size = usize::try_from(before_size).ok()?;
    let before_identity = file_identity(&before);
    let before_modified = before.modified().ok()?;
    let mut handle = std::fs::File::open(&real_source).ok()?;
    let opened = handle.metadata().ok()?;
    if !opened.is_file()
        || file_identity(&opened) != before_identity
        || opened.len() != before_size
    {
        return None;
    }
    let verified_path = realpath(&requested)?;
    if verified_path != real_source {
        return None;
    }
    let buffer_len = expected_size.checked_add(1)?;
    let mut bytes = vec![0u8; buffer_len];
    let mut offset = 0usize;
    while offset < bytes.len() {
        match handle.read(&mut bytes[offset..]) {
            Ok(0) => break,
            Ok(read) => offset += read,
            Err(_) => return None,
        }
    }
    let after = handle.metadata().ok()?;
    if offset != expected_size
        || after.len() != before_size
        || after.modified().ok()? != before_modified
    {
        return None;
    }
    bytes.truncate(offset);
    Some(bytes)
}

fn skip_escape(bytes: &[u8], index: usize) -> usize {
    if index + 1 < bytes.len() && bytes[index + 1].is_ascii_punctuation() {
        index + 2
    } else {
        index + 1
    }
}

fn unescape_markdown(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 1 < bytes.len()
            && bytes[index + 1].is_ascii_punctuation()
        {
            out.push(bytes[index + 1] as char);
            index += 2;
        } else {
            let ch = value[index..].chars().next().unwrap();
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

fn normalize_markdown_label(raw: &str) -> String {
    let unescaped = unescape_markdown(raw);
    let mut normalized = String::with_capacity(unescaped.len());
    let mut pending_space = false;
    for ch in unescaped.chars() {
        if matches!(ch, '\t' | '\n' | '\r' | ' ') {
            if !normalized.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            normalized.push(' ');
            pending_space = false;
        }
        normalized.push(ch);
    }
    normalized.to_lowercase()
}

fn is_link_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn skip_link_whitespace(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && is_link_whitespace(bytes[index]) {
        index += 1;
    }
    index
}

fn skip_space_tabs(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    index
}

fn backtick_run(bytes: &[u8], index: usize) -> usize {
    let mut end = index;
    while end < bytes.len() && bytes[end] == b'`' {
        end += 1;
    }
    end - index
}

fn code_span_end(bytes: &[u8], index: usize) -> Option<usize> {
    let length = backtick_run(bytes, index);
    if length == 0 {
        return None;
    }
    let mut cursor = index + length;
    while cursor < bytes.len() {
        if bytes[cursor] == b'`' {
            let candidate = backtick_run(bytes, cursor);
            if candidate == length {
                return Some(cursor + candidate);
            }
            cursor += candidate;
        } else {
            cursor += 1;
        }
    }
    None
}

fn image_description_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = skip_escape(bytes, index),
            b'`' => {
                if let Some(end) = code_span_end(bytes, index) {
                    index = end;
                } else {
                    index += backtick_run(bytes, index).max(1);
                }
            }
            b'[' => {
                depth += 1;
                index += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

fn reference_label_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = skip_escape(bytes, index),
            b'`' => {
                if let Some(end) = code_span_end(bytes, index) {
                    index = end;
                } else {
                    index += backtick_run(bytes, index).max(1);
                }
            }
            b']' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

fn parse_link_destination(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    if start >= bytes.len() {
        return None;
    }
    if bytes[start] == b'<' {
        let mut index = start + 1;
        while index < bytes.len() {
            match bytes[index] {
                b'\\' => index = skip_escape(bytes, index),
                b'>' => {
                    let raw = std::str::from_utf8(&bytes[start + 1..index]).ok()?;
                    return Some((unescape_markdown(raw), index + 1));
                }
                b'\n' | b'\r' => return None,
                _ => index += 1,
            }
        }
        return None;
    }
    let mut depth = 0i32;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\\' {
            index = skip_escape(bytes, index);
            continue;
        }
        if is_link_whitespace(byte) || byte < 0x20 {
            break;
        }
        match byte {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
        index += 1;
    }
    if depth != 0 {
        return None;
    }
    let raw = std::str::from_utf8(&bytes[start..index]).ok()?;
    Some((unescape_markdown(raw), index))
}

fn parse_link_title(bytes: &[u8], start: usize) -> Option<usize> {
    let close = match bytes.get(start)? {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index = skip_escape(bytes, index),
            b'\n' | b'\r' => return None,
            byte if byte == close => return Some(index + 1),
            _ => index += 1,
        }
    }
    None
}

fn parse_inline_image_target(bytes: &[u8], open_paren: usize) -> Option<(String, usize)> {
    let mut index = skip_link_whitespace(bytes, open_paren + 1);
    let (destination, after_destination) = parse_link_destination(bytes, index)?;
    index = skip_link_whitespace(bytes, after_destination);
    if bytes.get(index) == Some(&b')') {
        return Some((destination, index + 1));
    }
    let after_title = parse_link_title(bytes, index)?;
    index = skip_link_whitespace(bytes, after_title);
    (bytes.get(index) == Some(&b')')).then_some((destination, index + 1))
}

fn leading_spaces(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|byte| **byte == b' ').count()
}

fn fence_run(bytes: &[u8], start: usize) -> (u8, usize) {
    let Some(marker) = bytes.get(start).copied() else {
        return (0, 0);
    };
    if marker != b'`' && marker != b'~' {
        return (0, 0);
    }
    let mut end = start;
    while end < bytes.len() && bytes[end] == marker {
        end += 1;
    }
    (marker, end - start)
}

fn is_closing_fence(bytes: &[u8], marker: u8, minimum: usize) -> bool {
    let indent = leading_spaces(bytes);
    if indent > 3 {
        return false;
    }
    let (found, length) = fence_run(bytes, indent);
    found == marker
        && length >= minimum
        && bytes[indent + length..]
            .iter()
            .all(|byte| matches!(byte, b' ' | b'\t'))
}

fn starts_block_line(trimmed: &[u8]) -> bool {
    let Some(first) = trimmed.first().copied() else {
        return false;
    };
    if first == b'#' {
        let hashes = trimmed.iter().take_while(|byte| **byte == b'#').count();
        return hashes <= 6
            && (hashes == trimmed.len() || matches!(trimmed[hashes], b' ' | b'\t'));
    }
    if matches!(first, b'>' | b'<') {
        return true;
    }
    if matches!(first, b'-' | b'*' | b'_') && {
        let mut count = 0;
        let mut only_marker = true;
        for byte in trimmed {
            if *byte == first {
                count += 1;
            } else if !matches!(byte, b' ' | b'\t') {
                only_marker = false;
                break;
            }
        }
        only_marker && count >= 3
    } {
        return true;
    }
    if matches!(first, b'-' | b'+' | b'*') {
        return trimmed.len() == 1 || matches!(trimmed[1], b' ' | b'\t');
    }
    if first.is_ascii_digit() {
        let mut index = 0;
        while index < trimmed.len() && trimmed[index].is_ascii_digit() {
            index += 1;
        }
        if index > 0
            && index < trimmed.len()
            && matches!(trimmed[index], b'.' | b')')
            && (index + 1 == trimmed.len() || matches!(trimmed[index + 1], b' ' | b'\t'))
        {
            return true;
        }
    }
    if matches!(first, b'=' | b'-') {
        return trimmed
            .iter()
            .all(|byte| *byte == first || matches!(byte, b' ' | b'\t'))
            && trimmed.iter().any(|byte| *byte == first);
    }
    false
}

fn parse_definition_line(trimmed: &[u8]) -> Option<(String, String)> {
    if trimmed.first() != Some(&b'[') {
        return None;
    }
    let mut index = 1;
    while index < trimmed.len() {
        match trimmed[index] {
            b'\\' => index = skip_escape(trimmed, index),
            b'[' => return None,
            b']' => break,
            _ => index += 1,
        }
    }
    if trimmed.get(index) != Some(&b']') {
        return None;
    }
    let label_raw = std::str::from_utf8(&trimmed[1..index]).ok()?;
    if label_raw.is_empty() {
        return None;
    }
    index += 1;
    if trimmed.get(index) != Some(&b':') {
        return None;
    }
    index = skip_space_tabs(trimmed, index + 1);
    let (destination, _) = parse_link_destination(trimmed, index)?;
    Some((normalize_markdown_label(label_raw), destination))
}

struct MarkdownBlocks {
    definitions: HashMap<String, String>,
    skip: Vec<(usize, usize)>,
}

fn scan_markdown_blocks(text: &str) -> MarkdownBlocks {
    let mut definitions = HashMap::new();
    let mut skip = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut fence_start = 0usize;
    let mut paragraph_open = false;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        let line_end = offset;
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        let bytes = content.as_bytes();
        let indent = leading_spaces(bytes);

        if let Some((marker, length)) = fence {
            if is_closing_fence(bytes, marker, length) {
                fence = None;
                skip.push((fence_start, line_end));
            }
            continue;
        }
        if indent <= 3 {
            let (marker, length) = fence_run(bytes, indent);
            if matches!(marker, b'`' | b'~') && length >= 3 {
                fence = Some((marker, length));
                fence_start = line_start;
                paragraph_open = false;
                continue;
            }
        }
        let trimmed = &bytes[indent..];
        if trimmed.is_empty() {
            paragraph_open = false;
            continue;
        }
        if !paragraph_open {
            if let Some((identifier, destination)) = parse_definition_line(trimmed) {
                definitions.entry(identifier).or_insert(destination);
                skip.push((line_start, line_end));
                continue;
            }
            paragraph_open = !starts_block_line(trimmed);
        } else if starts_block_line(trimmed) {
            paragraph_open = false;
        }
    }
    if fence.is_some() {
        skip.push((fence_start, text.len()));
    }
    MarkdownBlocks { definitions, skip }
}

/// Upstream `imageReferences`: image/imageReference AST nodes only, resolved
/// through the first matching definition, deduped, and capped before staging.
#[allow(dead_code)]
pub(crate) fn assistant_image_references(text: &str) -> Vec<String> {
    if !text.contains("![") || utf16_units(text) > PROVIDER_SEND_TURN_MAX_INPUT_CHARS {
        return Vec::new();
    }
    let blocks = scan_markdown_blocks(text);
    let bytes = text.as_bytes();
    let mut references = Vec::new();
    let mut seen = HashSet::new();
    let mut skip_index = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        while skip_index < blocks.skip.len() && index >= blocks.skip[skip_index].1 {
            skip_index += 1;
        }
        if skip_index < blocks.skip.len() && index >= blocks.skip[skip_index].0 {
            index = blocks.skip[skip_index].1;
            skip_index += 1;
            continue;
        }
        if references.len() >= PROVIDER_SEND_TURN_MAX_ATTACHMENTS {
            break;
        }
        match bytes[index] {
            b'\\' => index = skip_escape(bytes, index),
            b'`' => {
                let length = backtick_run(bytes, index);
                if let Some(end) = code_span_end(bytes, index) {
                    index = end;
                } else {
                    index += length.max(1);
                }
            }
            b'!' if bytes.get(index + 1) == Some(&b'[') => {
                let Some(close) = image_description_end(bytes, index + 2) else {
                    index += 1;
                    continue;
                };
                let alt = std::str::from_utf8(&bytes[index + 2..close]).unwrap_or("");
                match bytes.get(close + 1) {
                    Some(b'(') => {
                        let Some((destination, after)) =
                            parse_inline_image_target(bytes, close + 1)
                        else {
                            index += 1;
                            continue;
                        };
                        if let Some(reference) = local_image_reference(&destination) {
                            if seen.insert(reference.clone()) {
                                references.push(reference);
                            }
                        }
                        index = after;
                    }
                    Some(b'[') => {
                        if let Some(label_end) = reference_label_end(bytes, close + 2) {
                            let label_raw =
                                std::str::from_utf8(&bytes[close + 2..label_end]).unwrap_or("");
                            let identifier = if label_raw.is_empty() {
                                normalize_markdown_label(alt)
                            } else {
                                normalize_markdown_label(label_raw)
                            };
                            if let Some(destination) = blocks.definitions.get(&identifier) {
                                if let Some(reference) = local_image_reference(destination) {
                                    if seen.insert(reference.clone()) {
                                        references.push(reference);
                                    }
                                }
                            }
                            index = label_end + 1;
                        } else {
                            let identifier = normalize_markdown_label(alt);
                            if let Some(destination) = blocks.definitions.get(&identifier) {
                                if let Some(reference) = local_image_reference(destination) {
                                    if seen.insert(reference.clone()) {
                                        references.push(reference);
                                    }
                                }
                            }
                            index = close + 1;
                        }
                    }
                    _ => {
                        let identifier = normalize_markdown_label(alt);
                        if let Some(destination) = blocks.definitions.get(&identifier) {
                            if let Some(reference) = local_image_reference(destination) {
                                if seen.insert(reference.clone()) {
                                    references.push(reference);
                                }
                            }
                        }
                        index = close + 1;
                    }
                }
            }
            _ => index += 1,
        }
    }
    references
}

#[allow(dead_code)]
const MANAGED_ATTACHMENT_STAGING_TTL_MS: i64 = 60 * 60 * 1_000;
#[allow(dead_code)]
const ASSISTANT_IMAGE_CANCEL_REASON: &str = "assistant-image-completion-not-committed";

#[allow(dead_code)]
pub(crate) struct StageAssistantImageAttachmentsInput<'a> {
    pub text: &'a str,
    pub thread_id: &'a str,
    pub message_id: &'a str,
    pub command_id: &'a str,
    pub cwd: &'a Path,
    pub source_roots: &'a [PathBuf],
    pub additional_source_roots: Option<&'a [PathBuf]>,
    pub attachments_dir: &'a Path,
    pub existing_attachments: &'a [Value],
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StagedAssistantImageAttachments {
    pub attachments: Vec<Value>,
    pub attachment_ids: Vec<String>,
}

#[allow(dead_code)]
pub(crate) fn assistant_image_attachment_id(
    thread_id: &str,
    message_id: &str,
    source_path: &str,
    command_id: &str,
) -> String {
    let input =
        serde_json::to_string(&json!([thread_id, message_id, source_path, command_id]))
            .unwrap_or_default();
    let digest = crate::attachments_http::sha256_hex(input.as_bytes());
    format!("att_v2_{}", digest.chars().take(32).collect::<String>())
}

#[allow(dead_code)]
fn assistant_image_mime_for_path(source_path: &str) -> Option<&'static str> {
    let mime = crate::local_image::local_image_mime_for(source_path);
    mime.starts_with("image/").then_some(mime)
}

#[allow(dead_code)]
fn cancel_assistant_image_attachments_at(
    conn: &rusqlite::Connection,
    attachment_ids: &[String],
    owner_kind: &str,
    owner_id: &str,
    requested_at: &str,
) {
    for attachment_id in attachment_ids {
        let _ = crate::attachments_http::cancel_staged(
            conn,
            attachment_id,
            owner_kind,
            owner_id,
            ASSISTANT_IMAGE_CANCEL_REASON,
            requested_at,
        );
    }
}

#[allow(dead_code)]
pub(crate) fn cancel_assistant_image_attachments(
    conn: &rusqlite::Connection,
    attachment_ids: &[String],
) {
    let now = crate::todo::iso_now_ms();
    let principal = current_principal();
    cancel_assistant_image_attachments_at(
        conn,
        attachment_ids,
        principal.owner_kind(),
        principal.owner_id(),
        &now,
    );
}

#[allow(dead_code)]
struct ReservedAssistantImage {
    attachment_id: String,
    thread_id: String,
    owner_kind: String,
    owner_id: String,
    original_name: String,
    mime_type: String,
    reserved_bytes: i64,
    relative_path: String,
}

#[allow(dead_code)]
struct StoredAssistantImage {
    id: String,
    name: String,
    mime_type: String,
    size_bytes: i64,
}

#[allow(dead_code)]
fn resolve_attachment_storage_path(root: &Path, relative_path: &str) -> Option<PathBuf> {
    let normalized = normalize_relative_path(relative_path)?;
    let root_absolute = absolute_lexical_cwd(root)?;
    let file_path = lexical_normalize(&root_absolute.join(&normalized));
    (file_path != root_absolute && is_contained_path(&root_absolute, &file_path))
        .then_some(file_path)
}

#[allow(dead_code)]
fn ensure_private_directory(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

#[allow(dead_code)]
fn persist_reserved_assistant_image(
    conn: &rusqlite::Connection,
    reservation: &ReservedAssistantImage,
    bytes: &[u8],
    attachments_dir: &Path,
    now_ms: i64,
    now: &str,
) -> Result<StoredAssistantImage, WsErr> {
    let size_bytes = bytes.len() as i64;
    if bytes.is_empty() || size_bytes > reservation.reserved_bytes {
        let _ = crate::attachments_http::cancel_staged(
            conn,
            &reservation.attachment_id,
            &reservation.owner_kind,
            &reservation.owner_id,
            "upload-size-mismatch",
            now,
        );
        return Err(err("Attachment is empty or larger than its reservation."));
    }
    let Some(final_path) =
        resolve_attachment_storage_path(attachments_dir, &reservation.relative_path)
    else {
        return Err(err("Attachment storage path is invalid."));
    };
    let staging_dir = attachments_dir.join(".staging");
    let temporary_path = staging_dir.join(format!("{}.part", reservation.attachment_id));
    let sha256 = crate::attachments_http::sha256_hex(bytes);

    let write_result = (|| -> std::io::Result<()> {
        ensure_private_directory(attachments_dir)?;
        ensure_private_directory(&staging_dir)?;
        if let Some(parent) = final_path.parent() {
            ensure_private_directory(parent)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary_path)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(
                &temporary_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
        std::fs::rename(&temporary_path, &final_path)?;
        #[cfg(unix)]
        {
            let attachments_root = absolute_lexical_cwd(attachments_dir).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "attachments root unavailable",
                )
            })?;
            let mut directory_to_sync = final_path.parent().map(Path::to_path_buf);
            while let Some(directory) = directory_to_sync {
                if let Ok(handle) = std::fs::File::open(&directory) {
                    let _ = handle.sync_all();
                }
                if directory == attachments_root {
                    break;
                }
                let Some(parent) = directory.parent() else {
                    break;
                };
                if parent == directory {
                    break;
                }
                if parent != attachments_root
                    && !is_contained_path(&attachments_root, parent)
                {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "Managed attachment directory escaped its storage root.",
                    ));
                }
                directory_to_sync = Some(parent.to_path_buf());
            }
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = crate::attachments_http::cancel_staged(
            conn,
            &reservation.attachment_id,
            &reservation.owner_kind,
            &reservation.owner_id,
            "upload-write-failed",
            now,
        );
        let _ = std::fs::remove_file(&temporary_path);
        return Err(err("Failed to persist attachment bytes."));
    }

    let staging_expires_at =
        crate::todo::iso_from_ms(now_ms + MANAGED_ATTACHMENT_STAGING_TTL_MS);
    let finalized = conn
        .execute(
            "UPDATE managed_attachment_blobs \
             SET state='staged', size_bytes=?3, sha256=?4, staging_expires_at=?5, updated_at=?6 \
             WHERE attachment_id=?1 AND owner_thread_id=?2 \
               AND owner_kind=?7 AND owner_id=?8 \
               AND state='uploading' AND ?3 >= 0 AND ?3 <= reserved_bytes",
            params![
                reservation.attachment_id,
                reservation.thread_id,
                size_bytes,
                sha256,
                staging_expires_at,
                now,
                &reservation.owner_kind,
                &reservation.owner_id,
            ],
        )
        .unwrap_or(0);
    if finalized != 1 {
        let _ = crate::attachments_http::cancel_staged(
            conn,
            &reservation.attachment_id,
            &reservation.owner_kind,
            &reservation.owner_id,
            "upload-finalize-failed",
            now,
        );
        return Err(err(
            "Attachment reservation expired before finalization.",
        ));
    }
    Ok(StoredAssistantImage {
        id: reservation.attachment_id.clone(),
        name: reservation.original_name.clone(),
        mime_type: reservation.mime_type.clone(),
        size_bytes,
    })
}

#[allow(dead_code)]
fn image_attachment_from_blob(
    attachment_id: &str,
    source_path: &str,
    name: &str,
    mime_type: &str,
    size_bytes: i64,
) -> Value {
    json!({
        "type": "image",
        "id": attachment_id,
        "sourcePath": source_path,
        "name": name,
        "mimeType": mime_type,
        "sizeBytes": size_bytes,
    })
}

/// Port of upstream `stageAssistantImageAttachments`: snapshot authorized
/// inline assistant image references into the managed attachment store,
/// reserving each upload before persisting bytes and keeping per-image failures
/// isolated from the rest of the completion.
#[allow(dead_code)]
pub(crate) fn stage_assistant_image_attachments(
    conn: &rusqlite::Connection,
    input: &StageAssistantImageAttachmentsInput<'_>,
) -> Result<StagedAssistantImageAttachments, WsErr> {
    let references = assistant_image_references(input.text);
    if references.is_empty() {
        return Ok(StagedAssistantImageAttachments {
            attachments: Vec::new(),
            attachment_ids: Vec::new(),
        });
    }
    crate::attachments_http::ensure_managed_schema(conn);
    let principal = current_principal();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let now = crate::todo::iso_from_ms(now_ms);
    let mut real_roots: Vec<PathBuf> = input
        .source_roots
        .iter()
        .filter_map(|root| realpath(root))
        .collect();
    let mut discovered_additional_roots = false;
    let mut attempted_ids: Vec<String> = Vec::new();
    let staged = (|| -> Result<Vec<Value>, WsErr> {
        let mut attachments = Vec::new();
        for source_path in &references {
            let existing = input.existing_attachments.iter().find(|attachment| {
                attachment.get("type").and_then(Value::as_str) == Some("image")
                    && attachment.get("sourcePath").and_then(Value::as_str)
                        == Some(source_path.as_str())
            });
            let attachment_id = existing
                .and_then(|attachment| attachment.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    assistant_image_attachment_id(
                        input.thread_id,
                        input.message_id,
                        source_path,
                        input.command_id,
                    )
                });
            let mut created_ids: Vec<String> = Vec::new();
            let outcome: Result<Option<Value>, WsErr> = (|| {
                if let Some(blob) = crate::attachments_http::find_server_owned(
                    conn,
                    &attachment_id,
                    input.thread_id,
                    principal.owner_kind(),
                    principal.owner_id(),
                    &now,
                ) {
                    let eligible = blob.kind == "image"
                        && blob.size_bytes.is_some()
                        && (blob.state != "claimed"
                            || blob.claim_message_id.as_deref() == Some(input.message_id));
                    if !eligible {
                        return Ok(None);
                    }
                    return Ok(Some(image_attachment_from_blob(
                        &attachment_id,
                        source_path,
                        &blob.original_name,
                        &blob.mime_type,
                        blob.size_bytes.unwrap_or(0),
                    )));
                }
                let Some(absolute_cwd) = absolute_lexical_cwd(input.cwd) else {
                    return Ok(None);
                };
                let Some(requested) = resolve_path_against_cwd(&absolute_cwd, source_path)
                else {
                    return Ok(None);
                };
                if let Some(additional_roots) = input.additional_source_roots {
                    if !discovered_additional_roots
                        && !is_contained_path(&absolute_cwd, &requested)
                    {
                        if let Some(real_candidate) = realpath(&requested) {
                            if !real_roots
                                .iter()
                                .any(|root| is_contained_path(root, &real_candidate))
                            {
                                discovered_additional_roots = true;
                                for root in additional_roots {
                                    if let Some(real_root) = realpath(root) {
                                        if !real_roots.contains(&real_root) {
                                            real_roots.push(real_root);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                let Some(bytes) = read_authorized_file_bytes_against_roots(
                    source_path,
                    input.cwd,
                    &real_roots,
                    PROVIDER_SEND_TURN_MAX_IMAGE_BYTES,
                ) else {
                    return Ok(None);
                };
                let Some(mime_type) = assistant_image_mime_for_path(source_path) else {
                    return Ok(None);
                };
                let name = Path::new(source_path)
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("")
                    .to_string();
                let (name, mime_type) = crate::attachments_http::validate_metadata(
                    "image",
                    &name,
                    mime_type,
                )
                .map_err(err)?;
                if !crate::attachments_http::is_managed_attachment_id(&attachment_id) {
                    return Err(err("Managed attachment identity is invalid."));
                }
                let extension = crate::attachments_http::inferred_attachment_extension(
                    "image",
                    &mime_type,
                    &name,
                );
                let hash_hex = attachment_id
                    .strip_prefix("att_v2_")
                    .unwrap_or_default();
                let prefix = &hash_hex[..hash_hex.len().min(2)];
                let relative_path = format!("objects/{prefix}/{attachment_id}{extension}");
                let reserved_bytes = bytes.len() as i64;
                let outcome = crate::attachments_http::reserve_managed_upload(
                    conn,
                    &attachment_id,
                    input.thread_id,
                    principal.owner_kind(),
                    principal.owner_id(),
                    "image",
                    &name,
                    &mime_type,
                    reserved_bytes,
                    &relative_path,
                    &now,
                )
                .map_err(|database_error| {
                    err(format!(
                        "Could not reserve assistant image attachment: {database_error}"
                    ))
                })?;
                match outcome {
                    crate::attachments_http::ReserveOutcome::Reserved => {}
                    crate::attachments_http::ReserveOutcome::Conflict => {
                        return Err(err("Could not reserve attachment storage."));
                    }
                    crate::attachments_http::ReserveOutcome::QuotaExceeded => {
                        return Err(err("Managed attachment storage quota exceeded."));
                    }
                }
                created_ids.push(attachment_id.clone());
                let reservation = ReservedAssistantImage {
                    attachment_id: attachment_id.clone(),
                    thread_id: input.thread_id.to_string(),
                    owner_kind: principal.owner_kind().to_string(),
                    owner_id: principal.owner_id().to_string(),
                    original_name: name,
                    mime_type,
                    reserved_bytes,
                    relative_path,
                };
                let stored = persist_reserved_assistant_image(
                    conn,
                    &reservation,
                    &bytes,
                    input.attachments_dir,
                    now_ms,
                    &now,
                )?;
                Ok(Some(image_attachment_from_blob(
                    &stored.id,
                    source_path,
                    &stored.name,
                    &stored.mime_type,
                    stored.size_bytes,
                )))
            })();
            attempted_ids.extend(created_ids.iter().cloned());
            match outcome {
                Ok(Some(attachment)) => attachments.push(attachment),
                Ok(None) => {}
                Err(_) => {
                    cancel_assistant_image_attachments_at(
                        conn,
                        &created_ids,
                        principal.owner_kind(),
                        principal.owner_id(),
                        &now,
                    );
                }
            }
        }
        Ok(attachments)
    })();
    match staged {
        Ok(attachments) => {
            let attachment_ids = attachments
                .iter()
                .filter_map(|attachment| {
                    attachment
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect();
            Ok(StagedAssistantImageAttachments {
                attachments,
                attachment_ids,
            })
        }
        Err(error) => {
            cancel_assistant_image_attachments_at(
                conn,
                &attempted_ids,
                principal.owner_kind(),
                principal.owner_id(),
                &now,
            );
            Err(error)
        }
    }
}

/// Deterministic provider completion command identity. Upstream derives this
/// from the provider runtime event id; native runners stream directly without
/// a durable runtime event, so the thread/turn/message triple stands in while
/// keeping retries of one completion idempotent and giving a later turn a new
/// reservation identity after rejection.
pub(crate) fn assistant_completion_command_id(
    thread_id: &str,
    turn_id: &str,
    message_id: &str,
) -> String {
    format!("provider:{thread_id}:{turn_id}:assistant-complete:{message_id}")
}

fn accepted_assistant_completion_payload(
    conn: &rusqlite::Connection,
    command_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Result<Option<Value>, WsErr> {
    let receipt: Option<(String, i64)> = conn
        .query_row(
            "SELECT status, result_sequence FROM orchestration_command_receipts \
             WHERE command_id = ?1",
            params![command_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| err(format!("read command receipt: {error}")))?;
    let Some((status, result_sequence)) = receipt else {
        return Ok(None);
    };
    if status != "accepted" {
        return Ok(None);
    }
    let event: Option<(String, Option<String>, String)> = conn
        .query_row(
            "SELECT event_type, command_id, payload_json FROM orchestration_events \
             WHERE sequence = ?1",
            params![result_sequence],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| err(format!("read accepted assistant message event: {error}")))?;
    let Some((event_type, event_command_id, payload_json)) = event else {
        return Err(err("The accepted assistant message event is unavailable."));
    };
    let payload: Value = serde_json::from_str(&payload_json)
        .map_err(|error| err(format!("decode accepted assistant message event: {error}")))?;
    let matches = event_type == "thread.message-sent"
        && event_command_id.as_deref() == Some(command_id)
        && payload.get("threadId").and_then(Value::as_str) == Some(thread_id)
        && payload.get("messageId").and_then(Value::as_str) == Some(message_id)
        && payload.get("role").and_then(Value::as_str) == Some("assistant");
    if !matches {
        return Err(err("The accepted assistant message event is unavailable."));
    }
    Ok(Some(payload))
}

pub(crate) fn assistant_completion_already_committed(
    conn: &rusqlite::Connection,
    command_id: &str,
    thread_id: &str,
    message_id: &str,
) -> Result<bool, WsErr> {
    Ok(
        accepted_assistant_completion_payload(conn, command_id, thread_id, message_id)?
            .is_some(),
    )
}

/// Upstream `resolveThreadWorkspaceCwd` over the native projection:
/// worktree mode prefers a contained working directory, otherwise the
/// materialized worktree; local mode prefers the working directory then the
/// project workspace, except chat projects only have a root once materialized.
fn thread_workspace_cwd(
    conn: &rusqlite::Connection,
    thread_id: &str,
) -> Option<PathBuf> {
    let row: Option<(
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT t.env_mode, t.worktree_path, t.working_directory, p.kind, p.workspace_root \
             FROM projection_threads t \
             JOIN projection_projects p ON p.project_id = t.project_id \
             WHERE t.thread_id = ?1",
            params![thread_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten();
    let (env_mode, worktree_path, working_directory, project_kind, workspace_root) = row?;
    let nonempty = |value: Option<String>| value.filter(|text| !text.is_empty());
    let worktree_path = nonempty(worktree_path);
    let working_directory = nonempty(working_directory);
    let workspace_root = nonempty(workspace_root);
    let mode = if worktree_path.is_some() {
        "worktree".to_string()
    } else {
        env_mode.unwrap_or_else(|| "local".to_string())
    };
    let project_cwd = if project_kind.as_deref() == Some("chat") && worktree_path.is_none() {
        None
    } else {
        workspace_root
    };
    let cwd = if mode == "worktree" {
        match (worktree_path, working_directory) {
            (Some(worktree), Some(working)) => {
                let normalized = working.replace('\\', "/");
                let has_parent_segment =
                    normalized.split('/').any(|segment| segment == "..");
                if !has_parent_segment
                    && is_contained_path(Path::new(&worktree), Path::new(&working))
                {
                    Some(working)
                } else {
                    Some(worktree)
                }
            }
            (Some(worktree), None) => Some(worktree),
            _ => None,
        }
    } else {
        working_directory.or(project_cwd)
    };
    cwd.map(PathBuf::from)
}

fn parse_local_preview_worktree_roots(stdout: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for record in stdout.split("\0\0") {
        let fields: Vec<&str> = record.split('\0').collect();
        if fields
            .iter()
            .any(|field| field.starts_with("prunable"))
        {
            continue;
        }
        for field in fields {
            let Some(candidate) = field.strip_prefix("worktree ") else {
                continue;
            };
            let path = Path::new(candidate);
            if !path.is_absolute() {
                continue;
            }
            let Some(real) = realpath(path) else {
                continue;
            };
            if real.is_dir() && !roots.contains(&real) {
                roots.push(real);
            }
        }
    }
    roots
}

/// Upstream `listLocalPreviewWorktreeRoots`: host-owned Git worktree roots for
/// explicit external image references, bounded by timeout/output and ignored
/// on any failure. Only roots containing the real cwd qualify.
fn list_local_preview_worktree_roots(cwd: &Path) -> Vec<PathBuf> {
    let Some(real_cwd) = realpath(cwd) else {
        return Vec::new();
    };
    let mut command = std::process::Command::new("git");
    command
        .args(["worktree", "list", "--porcelain", "-z"])
        .current_dir(&real_cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = crate::process_command::run_command_capture_with_timeout(
        command,
        std::time::Duration::from_millis(5_000),
        None,
        crate::process_command::CliCommandOptions {
            max_buffer_bytes: 256 * 1024,
            output_mode: crate::process_command::CliOutputMode::Error,
        },
    );
    let Ok(output) = output else {
        return Vec::new();
    };
    if output.timed_out || output.code != 0 {
        return Vec::new();
    }
    let roots = parse_local_preview_worktree_roots(&output.stdout);
    if roots.iter().any(|root| is_contained_path(root, &real_cwd)) {
        roots
    } else {
        Vec::new()
    }
}

fn should_discover_additional_source_roots(
    references: &[String],
    cwd: &Path,
    source_roots: &[PathBuf],
) -> bool {
    let Some(absolute_cwd) = absolute_lexical_cwd(cwd) else {
        return false;
    };
    let real_roots: Vec<PathBuf> = source_roots.iter().filter_map(|root| realpath(root)).collect();
    for reference in references {
        let Some(requested) = resolve_path_against_cwd(&absolute_cwd, reference) else {
            continue;
        };
        if is_contained_path(&absolute_cwd, &requested) {
            continue;
        }
        if let Some(real_candidate) = realpath(&requested) {
            if !real_roots
                .iter()
                .any(|root| is_contained_path(root, &real_candidate))
            {
                return true;
            }
        }
    }
    false
}

/// Port of upstream `stageInlineMessageImages`: before a provider completion
/// is written, snapshot only that message's inline image references into the
/// managed attachment store. Accepted completion receipts freeze the committed
/// attachment set; missing workspace context or staging failures never discard
/// the assistant answer.
pub(crate) fn stage_inline_message_images(
    conn: &rusqlite::Connection,
    thread_id: &str,
    message_id: &str,
    command_id: &str,
    appended_text: &str,
    attachments_dir: &Path,
) -> Result<Option<Vec<Value>>, WsErr> {
    if let Some(payload) =
        accepted_assistant_completion_payload(conn, command_id, thread_id, message_id)?
    {
        let attachments: Vec<Value> = payload
            .get("attachments")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item.get("type").and_then(Value::as_str) == Some("image"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        return Ok((!attachments.is_empty()).then_some(attachments));
    }
    let staged = (|| -> Result<Option<Vec<Value>>, WsErr> {
        let stored: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT text, attachments_json FROM projection_thread_messages \
                 WHERE thread_id = ?1 AND message_id = ?2",
                params![thread_id, message_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|error| err(format!("read projection message: {error}")))?;
        let Some((stored_text, stored_attachments_json)) = stored else {
            return Ok(None);
        };
        let text = format!("{stored_text}{appended_text}");
        if !text.contains("![") {
            return Ok(None);
        }
        let Some(cwd) = thread_workspace_cwd(conn, thread_id) else {
            return Ok(None);
        };
        let existing_attachments: Vec<Value> = stored_attachments_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let source_roots = vec![cwd.clone()];
        let references = assistant_image_references(&text);
        let additional_roots =
            if should_discover_additional_source_roots(&references, &cwd, &source_roots) {
                list_local_preview_worktree_roots(&cwd)
            } else {
                Vec::new()
            };
        let staged = stage_assistant_image_attachments(
            conn,
            &StageAssistantImageAttachmentsInput {
                text: &text,
                thread_id,
                message_id,
                command_id,
                cwd: &cwd,
                source_roots: &source_roots,
                additional_source_roots: (!additional_roots.is_empty())
                    .then_some(additional_roots.as_slice()),
                attachments_dir,
                existing_attachments: &existing_attachments,
            },
        )?;
        Ok((!staged.attachments.is_empty()).then_some(staged.attachments))
    })();
    match staged {
        Ok(result) => Ok(result),
        Err(error) => {
            eprintln!("assistant image snapshots unavailable: {}", error.0);
            Ok(None)
        }
    }
}

/// Claim staged inline images for the accepted assistant completion. Mirrors
/// upstream claim semantics: ownership must match, a staged row must still be
/// within its TTL, and an already claimed row is only reusable for the same
/// message. Callers wrap this in the completion transaction so a rejection
/// rolls back every claim and leaves the staged rows available for reclaim.
pub(crate) fn claim_assistant_image_attachments(
    conn: &rusqlite::Connection,
    command_id: &str,
    thread_id: &str,
    message_id: &str,
    attachments: &[Value],
) -> Result<(), WsErr> {
    let mut ids: Vec<String> = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if attachment.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let id = attachment.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(err("Managed attachment claim was rejected: missing."));
        }
        if ids.iter().any(|existing| existing == id) {
            return Err(err(
                "Managed attachment claim was rejected: duplicate-id.",
            ));
        }
        ids.push(id.to_string());
    }
    if ids.is_empty() {
        return Ok(());
    }
    let principal = current_principal();
    let now = crate::todo::iso_now_ms();
    for id in &ids {
        let updated = conn
            .execute(
                "UPDATE managed_attachment_blobs \
                 SET state = 'claimed', \
                     claim_command_id = COALESCE(claim_command_id, ?1), \
                     claim_message_id = ?2, \
                     claimed_at = COALESCE(claimed_at, ?3), \
                     staging_expires_at = NULL, \
                     updated_at = ?3 \
                 WHERE attachment_id = ?4 \
                   AND owner_thread_id = ?5 \
                   AND owner_kind = ?6 \
                   AND owner_id = ?7 \
                   AND ( \
                     (state = 'staged' AND staging_expires_at IS NOT NULL AND staging_expires_at > ?3) \
                     OR (state = 'claimed' AND claim_message_id = ?2) \
                   )",
                params![
                    command_id,
                    message_id,
                    now,
                    id,
                    thread_id,
                    principal.owner_kind(),
                    principal.owner_id(),
                ],
            )
            .map_err(|error| err(format!("claim managed attachments: {error}")))?;
        if updated != 1 {
            return Err(err("Managed attachment claim was rejected."));
        }
    }
    Ok(())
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

    #[test]
    fn local_image_reference_matches_upstream_decode_and_scope() {
        assert_eq!(
            local_image_reference("./first image.png").as_deref(),
            Some("./first image.png")
        );
        assert_eq!(
            local_image_reference("./literal%2520.png").as_deref(),
            Some("./literal%20.png")
        );
        assert_eq!(
            local_image_reference("./bad%zz.png").as_deref(),
            Some("./bad%zz.png")
        );
        assert_eq!(
            local_image_reference("../sibling/photo.PNG").as_deref(),
            Some("../sibling/photo.PNG")
        );
        assert_eq!(
            local_image_reference("  ./padded.png  ").as_deref(),
            Some("./padded.png")
        );
        assert_eq!(
            local_image_reference("https://example.invalid/image.png"),
            None
        );
        assert_eq!(local_image_reference("data:image/png;base64,AAAA"), None);
        assert_eq!(local_image_reference("C:relative.png"), None);
        assert_eq!(
            local_image_reference("C:/preview/drive shot.png").as_deref(),
            Some("C:/preview/drive shot.png")
        );
        assert_eq!(
            local_image_reference("C:\\preview\\drive shot.png").as_deref(),
            Some("C:\\preview\\drive shot.png")
        );
        assert_eq!(
            local_image_reference("\\\\server\\share\\image.png").as_deref(),
            Some("\\\\server\\share\\image.png")
        );
        assert_eq!(
            local_image_reference("file:///C:/preview/drive%20shot.png").as_deref(),
            Some("C:/preview/drive shot.png")
        );
        assert_eq!(
            local_image_reference("file://localhost/tmp/a%2520b.png").as_deref(),
            Some("/tmp/a%20b.png")
        );
        assert_eq!(
            local_image_reference("file:///tmp/a.png?x=1#y").as_deref(),
            Some("/tmp/a.png")
        );
        assert_eq!(local_image_reference("file://server/share/a.png"), None);
        assert_eq!(local_image_reference("FILE:///tmp/a.png"), None);
        assert_eq!(local_image_reference("./notes.txt"), None);
        assert_eq!(local_image_reference("./image\0.png"), None);
        assert_eq!(
            local_image_reference(&format!("./{}.png", "a".repeat(4091))),
            None
        );
    }

    #[test]
    fn assistant_image_references_selects_local_images_only() {
        let text = [
            "![legitimate](../sibling/first.png)",
            "![escaped](./escape.png)",
            "![URI](file:///tmp/inside%20space.png)",
            "![drive URI](file:///C:/preview/drive%20shot.png)",
            "![literal][named]",
            "[named]: ./literal%2520.png",
            "`![code](./code-only.png)`",
            "```md\n![fenced](./code-only.png)\n```",
            "[ordinary](./code-only.png)",
            "![network](https://example.invalid/image.png)",
        ]
        .join("\n\n");
        assert_eq!(
            assistant_image_references(&text),
            vec![
                "../sibling/first.png",
                "./escape.png",
                "/tmp/inside space.png",
                "C:/preview/drive shot.png",
                "./literal%20.png",
            ]
        );
    }

    #[test]
    fn assistant_image_references_resolves_reference_forms_and_first_definition() {
        let text = "[Short]: ./short.png\n\n![a][short] ![b][SHORT] ![short][] ![short]\n\n[short]: ./second.png";
        assert_eq!(
            assistant_image_references(text),
            vec!["./short.png".to_string()]
        );
    }

    #[test]
    fn assistant_image_references_uses_angle_destinations_and_ignores_fenced_definitions() {
        let text = "[angle]: <./angle file.png>\n\n![a][angle]\n\n```\n[fenced]: ./fenced.png\n```\n\n![b][fenced]";
        assert_eq!(
            assistant_image_references(text),
            vec!["./angle file.png".to_string()]
        );
    }

    #[test]
    fn assistant_image_references_excludes_code_and_ordinary_links() {
        let text = [
            "\\![escaped](./escaped.png)",
            "`![inline](./inline.png)`",
            "``![double](./double.png)``",
            "~~~\n![fenced](./fenced.png)\n~~~",
            "[ordinary](./ordinary.png)",
            "[![inside link](./inside-link.png)](https://example.invalid)",
            "![kept](./kept.png)",
        ]
        .join("\n\n");
        assert_eq!(
            assistant_image_references(&text),
            vec!["./inside-link.png".to_string(), "./kept.png".to_string()]
        );
    }

    #[test]
    fn assistant_image_references_parses_titles_and_balanced_destinations() {
        let text = r#"![a](./one%20file.png "title") ![b](./two(1).png) ![c](<./three file.png> "t")"#;
        assert_eq!(
            assistant_image_references(text),
            vec![
                "./one file.png".to_string(),
                "./two(1).png".to_string(),
                "./three file.png".to_string(),
            ]
        );
    }

    #[test]
    fn assistant_image_references_dedupes_and_caps_at_twenty() {
        let duplicates = "![a](./same.png) ![b](./same%2Epng)";
        assert_eq!(
            assistant_image_references(duplicates),
            vec!["./same.png".to_string()]
        );

        let mut text = String::new();
        for index in 0..25 {
            text.push_str(&format!("![image {index}](./image-{index}.png)\n\n"));
        }
        let references = assistant_image_references(&text);
        assert_eq!(references.len(), 20);
        assert_eq!(references[0], "./image-0.png");
        assert_eq!(references[19], "./image-19.png");
    }

    #[test]
    fn assistant_image_references_honors_input_limits_and_unsupported_extensions() {
        assert!(assistant_image_references("no images here").is_empty());
        assert!(assistant_image_references("![x](./notes.txt)").is_empty());
        assert!(assistant_image_references("![x]()").is_empty());
        assert!(assistant_image_references("![x][missing]").is_empty());

        let mut oversized = "a".repeat(PROVIDER_SEND_TURN_MAX_INPUT_CHARS);
        oversized.push_str("![x](./x.png)");
        assert!(assistant_image_references(&oversized).is_empty());
    }

    #[test]
    fn read_authorized_file_bytes_resolves_relative_and_absolute_paths() {
        let root = test_root("authorized-read");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        let file = root.join("assets").join("photo.png");
        std::fs::write(&file, b"image-bytes").unwrap();

        let relative = read_authorized_file_bytes(
            "./assets/../assets/photo.png",
            &root,
            &[],
            PROVIDER_SEND_TURN_MAX_IMAGE_BYTES,
        );
        assert_eq!(relative.as_deref(), Some(&b"image-bytes"[..]));

        let absolute = file.to_str().unwrap();
        let from_absolute = read_authorized_file_bytes(
            absolute,
            &root,
            &[],
            PROVIDER_SEND_TURN_MAX_IMAGE_BYTES,
        );
        assert_eq!(from_absolute.as_deref(), Some(&b"image-bytes"[..]));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_authorized_file_bytes_rejects_missing_directories_empty_and_oversized() {
        let root = test_root("authorized-reject");
        std::fs::write(root.join("small.png"), b"1234").unwrap();
        std::fs::write(root.join("empty.png"), b"").unwrap();

        assert!(read_authorized_file_bytes("missing.png", &root, &[], 1024).is_none());
        assert!(read_authorized_file_bytes(".", &root, &[], 1024).is_none());
        assert!(read_authorized_file_bytes("empty.png", &root, &[], 1024).is_none());
        assert!(read_authorized_file_bytes("../", &root, &[], 1024).is_none());
        assert_eq!(
            read_authorized_file_bytes("small.png", &root, &[], 4).as_deref(),
            Some(&b"1234"[..])
        );
        assert!(read_authorized_file_bytes("small.png", &root, &[], 3).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_authorized_file_bytes_requires_explicit_additional_roots() {
        let cwd = test_root("authorized-cwd");
        let sibling = test_root("authorized-sibling");
        let outside = test_root("authorized-outside");
        std::fs::write(cwd.join("inside.png"), b"inside").unwrap();
        let sibling_file = sibling.join("photo.png");
        std::fs::write(&sibling_file, b"photo").unwrap();
        std::fs::write(outside.join("secret.png"), b"secret").unwrap();

        assert_eq!(
            read_authorized_file_bytes("inside.png", &cwd, &[], 1024).as_deref(),
            Some(&b"inside"[..])
        );
        let sibling_name = sibling.file_name().unwrap().to_str().unwrap();
        let relative_to_sibling = format!("../{sibling_name}/photo.png");
        assert!(read_authorized_file_bytes(&relative_to_sibling, &cwd, &[], 1024).is_none());
        assert_eq!(
            read_authorized_file_bytes(
                &relative_to_sibling,
                &cwd,
                std::slice::from_ref(&sibling),
                1024
            )
            .as_deref(),
            Some(&b"photo"[..])
        );
        assert_eq!(
            read_authorized_file_bytes(
                sibling_file.to_str().unwrap(),
                &cwd,
                std::slice::from_ref(&sibling),
                1024
            )
            .as_deref(),
            Some(&b"photo"[..])
        );
        assert!(read_authorized_file_bytes(
            outside.join("secret.png").to_str().unwrap(),
            &cwd,
            std::slice::from_ref(&sibling),
            1024
        )
        .is_none());

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&sibling);
        let _ = std::fs::remove_dir_all(&outside);
    }

    fn try_symlink_file(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    #[test]
    fn read_authorized_file_bytes_rejects_symlink_escapes_and_allows_in_root_links() {
        let cwd = test_root("authorized-link-cwd");
        let sibling = test_root("authorized-link-sibling");
        let real = cwd.join("real.png");
        std::fs::write(&real, b"cwd-image").unwrap();
        let sibling_file = sibling.join("photo.png");
        std::fs::write(&sibling_file, b"sibling-image").unwrap();

        if !try_symlink_file(&real, &cwd.join("alias.png")) {
            let _ = std::fs::remove_dir_all(&cwd);
            let _ = std::fs::remove_dir_all(&sibling);
            return;
        }
        assert_eq!(
            read_authorized_file_bytes("alias.png", &cwd, &[], 1024).as_deref(),
            Some(&b"cwd-image"[..])
        );

        let escape = cwd.join("escape.png");
        if !try_symlink_file(&sibling_file, &escape) {
            let _ = std::fs::remove_dir_all(&cwd);
            let _ = std::fs::remove_dir_all(&sibling);
            return;
        }
        assert!(read_authorized_file_bytes("escape.png", &cwd, &[], 1024).is_none());
        assert!(read_authorized_file_bytes(
            "escape.png",
            &cwd,
            std::slice::from_ref(&sibling),
            1024
        )
        .is_none());

        let reverse = sibling.join("reverse.png");
        if try_symlink_file(&real, &reverse) {
            assert!(read_authorized_file_bytes(
                reverse.to_str().unwrap(),
                &cwd,
                std::slice::from_ref(&sibling),
                1024
            )
            .is_none());
        }

        let _ = std::fs::remove_dir_all(&cwd);
        let _ = std::fs::remove_dir_all(&sibling);
    }

    #[test]
    fn read_authorized_file_bytes_enforces_exact_image_byte_limit() {
        let root = test_root("authorized-limit");
        let file = root.join("boundary.png");
        let limit = PROVIDER_SEND_TURN_MAX_IMAGE_BYTES;
        assert_eq!(limit, 10 * 1024 * 1024);

        let handle = std::fs::File::create(&file).unwrap();
        handle.set_len(limit).unwrap();
        drop(handle);
        let bytes = read_authorized_file_bytes("boundary.png", &root, &[], limit)
            .expect("exact limit accepted");
        assert_eq!(bytes.len() as u64, limit);

        let handle = std::fs::File::create(&file).unwrap();
        handle.set_len(limit + 1).unwrap();
        drop(handle);
        assert!(read_authorized_file_bytes("boundary.png", &root, &[], limit).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn sample_image_bytes() -> Vec<u8> {
        b"\x89PNG\r\n\x1a\nstage-fixture-image-bytes".to_vec()
    }

    fn managed_row(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> (
        String,
        String,
        String,
        String,
        String,
        String,
        i64,
        Option<i64>,
        Option<String>,
        String,
        String,
        Option<String>,
    ) {
        conn.query_row(
            "SELECT owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, delete_reason FROM managed_attachment_blobs WHERE attachment_id=?1",
            params![id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            },
        )
        .unwrap()
    }

    #[test]
    fn stage_assistant_image_attachments_scopes_roots_and_snapshots_staged_bytes() {
        let root = test_root("stage-scope");
        let cwd = root.join("project");
        let sibling = root.join("sibling");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let bytes = sample_image_bytes();
        std::fs::write(sibling.join("first.png"), &bytes).unwrap();
        std::fs::write(sibling.join("private.png"), &bytes).unwrap();
        std::fs::write(cwd.join("inside space.png"), &bytes).unwrap();
        std::fs::write(cwd.join("literal%20.png"), &bytes).unwrap();
        std::fs::write(cwd.join("code-only.png"), &bytes).unwrap();
        let escape = cwd.join("escape.png");
        let _escape_symlink_created =
            try_symlink_file(&sibling.join("private.png"), &escape);

        let drive_path = if cfg!(windows) {
            cwd.join("drive shot.png")
                .to_string_lossy()
                .replace('\\', "/")
        } else {
            "C:/preview/drive shot.png".to_string()
        };
        let drive_file = if cfg!(windows) {
            PathBuf::from(&drive_path)
        } else {
            cwd.join(&drive_path)
        };
        std::fs::create_dir_all(drive_file.parent().unwrap()).unwrap();
        std::fs::write(&drive_file, &bytes).unwrap();
        let inside_uri = reqwest::Url::from_file_path(cwd.join("inside space.png"))
            .expect("file url")
            .to_string();
        let drive_uri = format!("file:///{}", drive_path.replace(' ', "%20"));

        let text = [
            "![legitimate](../sibling/first.png)",
            "![escaped](./escape.png)",
            &format!("![URI]({inside_uri})"),
            &format!("![drive URI]({drive_uri})"),
            "![literal][named]",
            "[named]: ./literal%2520.png",
            "`![code](./code-only.png)`",
            "```md\n![fenced](./code-only.png)\n```",
            "[ordinary](./code-only.png)",
            "![network](https://example.invalid/image.png)",
        ]
        .join("\n\n");
        let attachments_dir = root.join("attachments");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let source_roots = vec![cwd.clone()];
        let additional_roots = vec![sibling.clone()];
        let staged = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text: &text,
                thread_id: "scope-thread",
                message_id: "scope-message",
                command_id: "scope-complete",
                cwd: &cwd,
                source_roots: &source_roots,
                additional_source_roots: Some(&additional_roots),
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("staged");
        let inside_expected = cwd
            .join("inside space.png")
            .to_string_lossy()
            .replace('\\', "/");
        assert_eq!(
            staged
                .attachments
                .iter()
                .map(|attachment| attachment["sourcePath"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "../sibling/first.png",
                inside_expected.as_str(),
                drive_path.as_str(),
                "./literal%20.png",
            ]
        );
        assert_eq!(staged.attachments.len(), 4);
        let ids: Vec<String> = staged
            .attachments
            .iter()
            .map(|attachment| attachment["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(staged.attachment_ids, ids);
        for id in &ids {
            assert!(crate::attachments_http::is_managed_attachment_id(id));
        }
        let before_expiry = crate::todo::iso_now_ms();
        let expected_sha256 = crate::attachments_http::sha256_hex(&bytes);
        for (index, attachment) in staged.attachments.iter().enumerate() {
            let id = attachment["id"].as_str().unwrap();
            assert_eq!(attachment["type"], "image");
            assert_eq!(attachment["mimeType"], "image/png");
            assert_eq!(attachment["sizeBytes"], bytes.len() as i64);
            assert_eq!(attachment["name"], ["first.png", "inside space.png", "drive shot.png", "literal%20.png"][index]);
            let row = managed_row(&conn, id);
            assert_eq!(row.0, "scope-thread");
            assert_eq!(row.1, "local-loopback");
            assert_eq!(row.2, "local-loopback");
            assert_eq!(row.3, "image");
            assert_eq!(row.6, bytes.len() as i64);
            assert_eq!(row.7, Some(bytes.len() as i64));
            assert_eq!(row.8.as_deref(), Some(expected_sha256.as_str()));
            assert_eq!(row.10, "staged");
            assert_eq!(row.11, None);
            assert!(row.9.starts_with(&format!("objects/{}/", &id[7..9])));
            assert!(row.9.ends_with(&format!("{id}.png")));
            let stored_path = attachments_dir.join(&row.9);
            assert_eq!(std::fs::read(&stored_path).unwrap(), bytes);
            let expires: String = conn
                .query_row(
                    "SELECT staging_expires_at FROM managed_attachment_blobs WHERE attachment_id=?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(expires > before_expiry);
        }
        let staged_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_blobs WHERE owner_thread_id='scope-thread'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(staged_count, 4);
        assert_eq!(
            std::fs::read_dir(attachments_dir.join(".staging"))
                .map(|entries| entries.count())
                .unwrap_or(0),
            0
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_assistant_image_attachments_requires_authorized_additional_root() {
        let root = test_root("stage-roots");
        let cwd = root.join("project");
        let sibling = root.join("sibling");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let bytes = sample_image_bytes();
        std::fs::write(sibling.join("photo.png"), &bytes).unwrap();
        std::fs::write(cwd.join("inside.png"), &bytes).unwrap();
        let text = "![a](../sibling/photo.png)\n\n![b](./inside.png)";
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let source_roots = vec![cwd.clone()];
        let attachments_dir = root.join("attachments");
        let without_additional = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "roots-thread",
                message_id: "roots-message",
                command_id: "roots-without",
                cwd: &cwd,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("staged without additional roots");
        assert_eq!(without_additional.attachments.len(), 1);
        assert_eq!(without_additional.attachments[0]["sourcePath"], "./inside.png");

        let additional_roots = vec![sibling.clone()];
        let with_additional = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "roots-thread",
                message_id: "roots-message",
                command_id: "roots-with",
                cwd: &cwd,
                source_roots: &source_roots,
                additional_source_roots: Some(&additional_roots),
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("staged with additional roots");
        assert_eq!(
            with_additional
                .attachments
                .iter()
                .map(|attachment| attachment["sourcePath"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["../sibling/photo.png", "./inside.png"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn assistant_image_attachment_id_is_deterministic_from_declared_inputs() {
        let expected_input = r#"["scope-thread","scope-message","../sibling/first.png","scope-complete"]"#;
        let expected_digest = crate::attachments_http::sha256_hex(expected_input.as_bytes());
        let expected = format!("att_v2_{}", &expected_digest[..32]);
        assert_eq!(
            assistant_image_attachment_id(
                "scope-thread",
                "scope-message",
                "../sibling/first.png",
                "scope-complete",
            ),
            expected
        );
        assert_ne!(
            assistant_image_attachment_id(
                "scope-thread",
                "scope-message",
                "../sibling/first.png",
                "other-completion",
            ),
            expected
        );
        assert_ne!(
            assistant_image_attachment_id(
                "other-thread",
                "scope-message",
                "../sibling/first.png",
                "scope-complete",
            ),
            expected
        );
    }

    #[test]
    fn stage_reuses_existing_server_blobs_and_isolates_retries_and_foreign_aliases() {
        let root = test_root("stage-existing");
        let source = root.join("image.png");
        let bytes = sample_image_bytes();
        std::fs::write(&source, &bytes).unwrap();
        let attachments_dir = root.join("attachments");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let source_roots = vec![root.clone()];
        let text = "![image](./image.png)";
        let foreign = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "other-thread",
                message_id: "other-message",
                command_id: "other-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("foreign stage");
        assert_eq!(foreign.attachments.len(), 1);
        let foreign_id = foreign.attachments[0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let foreign_reference = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "retry-thread",
                message_id: "retry-message",
                command_id: "foreign-alias-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &foreign.attachments,
            },
        )
        .expect("foreign alias isolated");
        assert!(foreign_reference.attachments.is_empty());
        assert!(foreign_reference.attachment_ids.is_empty());
        assert_eq!(managed_row(&conn, &foreign_id).10, "staged");

        let first = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "retry-thread",
                message_id: "retry-message",
                command_id: "rejected-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("first stage");
        assert_eq!(first.attachments.len(), 1);
        let first_id = first.attachments[0]["id"].as_str().unwrap().to_string();
        assert_ne!(first_id, foreign_id);
        cancel_assistant_image_attachments(&conn, &first.attachment_ids);
        let cancelled = managed_row(&conn, &first_id);
        assert_eq!(cancelled.10, "deleting");
        assert_eq!(cancelled.11.as_deref(), Some(ASSISTANT_IMAGE_CANCEL_REASON));
        let cancel_requested_at: Option<String> = conn
            .query_row(
                "SELECT delete_requested_at FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![first_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(cancel_requested_at.is_some_and(|value| !value.is_empty()));

        let second = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "retry-thread",
                message_id: "retry-message",
                command_id: "accepted-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("second stage");
        assert_eq!(second.attachments.len(), 1);
        let second_id = second.attachments[0]["id"].as_str().unwrap().to_string();
        assert_ne!(second_id, first_id);
        let staged_replay = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "retry-thread",
                message_id: "retry-message",
                command_id: "staged-replay-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &second.attachments,
            },
        )
        .expect("staged replay");
        assert_eq!(staged_replay.attachments, second.attachments);
        assert_eq!(managed_row(&conn, &second_id).10, "staged");
        conn.execute(
            "UPDATE managed_attachment_blobs SET state='claimed', claim_command_id='accepted-completion', claim_message_id='retry-message', claimed_at=?2, staging_expires_at=NULL WHERE attachment_id=?1",
            params![second_id, crate::todo::iso_now_ms()],
        )
        .unwrap();
        std::fs::remove_file(&source).unwrap();
        cancel_assistant_image_attachments(&conn, &second.attachment_ids);
        assert_eq!(managed_row(&conn, &second_id).10, "claimed");
        let replay = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "retry-thread",
                message_id: "retry-message",
                command_id: "next-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &second.attachments,
            },
        )
        .expect("replay stage");
        assert_eq!(replay.attachments, second.attachments);

        let mismatched = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "retry-thread",
                message_id: "different-message",
                command_id: "wrong-message-completion",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &second.attachments,
            },
        )
        .expect("mismatched replay");
        assert!(mismatched.attachments.is_empty());
        assert_eq!(managed_row(&conn, &second_id).10, "claimed");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_isolates_per_image_failures_and_cleans_up_failed_persist() {
        let root = test_root("stage-isolation");
        let bytes = sample_image_bytes();
        for name in ["valid1.png", "bad.png", "conflict.png", "valid2.png"] {
            std::fs::write(root.join(name), &bytes).unwrap();
        }
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let conflict_path = "./conflict.png";
        let conflict_id = assistant_image_attachment_id(
            "isolation-thread",
            "isolation-message",
            conflict_path,
            "isolation-complete",
        );
        insert_blob(
            &conn,
            &conflict_id,
            "other-thread",
            "other-message",
            "image",
            &format!("objects/{}/source.png", &conflict_id[7..9]),
            0,
            "staged",
        );
        let existing = vec![json!({
            "type": "image",
            "id": "not-a-managed-id",
            "sourcePath": "./bad.png",
        })];
        let text = "![a](./valid1.png)\n\n![b](./bad.png)\n\n![c](./missing.png)\n\n![d](./conflict.png)\n\n![e](./valid2.png)";
        let source_roots = vec![root.clone()];
        let attachments_dir = root.join("attachments");
        let staged = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text,
                thread_id: "isolation-thread",
                message_id: "isolation-message",
                command_id: "isolation-complete",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &existing,
            },
        )
        .expect("isolated stage");
        assert_eq!(
            staged
                .attachments
                .iter()
                .map(|attachment| attachment["sourcePath"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["./valid1.png", "./valid2.png"]
        );
        assert_eq!(managed_row(&conn, &conflict_id).10, "staged");
        assert_eq!(managed_row(&conn, &conflict_id).0, "other-thread");

        let blocker = root.join("attachments-blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let failed_persist = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text: "![persist](./valid1.png)",
                thread_id: "persist-thread",
                message_id: "persist-message",
                command_id: "persist-complete",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &blocker,
                existing_attachments: &[],
            },
        )
        .expect("persist failure isolated");
        assert!(failed_persist.attachments.is_empty());
        let persisted_id = assistant_image_attachment_id(
            "persist-thread",
            "persist-message",
            "./valid1.png",
            "persist-complete",
        );
        let failed_row = managed_row(&conn, &persisted_id);
        assert_eq!(failed_row.10, "deleting");
        assert_eq!(failed_row.11.as_deref(), Some("upload-write-failed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_enforces_reference_count_input_size_and_image_byte_caps() {
        let root = test_root("stage-caps");
        let bytes = sample_image_bytes();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let source_roots = vec![root.clone()];
        let attachments_dir = root.join("attachments");

        let mut text = String::new();
        for index in 0..21 {
            let name = format!("image-{index}.png");
            std::fs::write(root.join(&name), &bytes).unwrap();
            text.push_str(&format!("![image {index}](./{name})\n\n"));
        }
        let capped = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text: &text,
                thread_id: "caps-thread",
                message_id: "caps-message",
                command_id: "caps-complete",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("capped stage");
        assert_eq!(capped.attachments.len(), PROVIDER_SEND_TURN_MAX_ATTACHMENTS);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_blobs WHERE owner_thread_id='caps-thread'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 20);

        let oversized_text = format!(
            "{}![too long](./image-0.png)",
            "a".repeat(PROVIDER_SEND_TURN_MAX_INPUT_CHARS)
        );
        let skipped_long = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text: &oversized_text,
                thread_id: "long-thread",
                message_id: "long-message",
                command_id: "long-complete",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("long text skipped");
        assert!(skipped_long.attachments.is_empty());

        let huge = root.join("huge.png");
        let handle = std::fs::File::create(&huge).unwrap();
        handle
            .set_len(PROVIDER_SEND_TURN_MAX_IMAGE_BYTES + 1)
            .unwrap();
        drop(handle);
        let oversized_image = stage_assistant_image_attachments(
            &conn,
            &StageAssistantImageAttachmentsInput {
                text: "![huge](./huge.png)",
                thread_id: "huge-thread",
                message_id: "huge-message",
                command_id: "huge-complete",
                cwd: &root,
                source_roots: &source_roots,
                additional_source_roots: None,
                attachments_dir: &attachments_dir,
                existing_attachments: &[],
            },
        )
        .expect("oversized image skipped");
        assert!(oversized_image.attachments.is_empty());
        let huge_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_blobs WHERE owner_thread_id='huge-thread'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(huge_count, 0);
        assert!(assistant_image_mime_for_path("./photo.png").is_some());
        assert!(assistant_image_mime_for_path("./notes.txt").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_inline_message_images_replays_accepted_completion_attachments() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_events (
                sequence INTEGER PRIMARY KEY,
                event_type TEXT NOT NULL,
                command_id TEXT,
                payload_json TEXT NOT NULL
            );
            CREATE TABLE orchestration_command_receipts (
                command_id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                result_sequence INTEGER NOT NULL
            );",
        )
        .unwrap();
        let committed = json!([
            {"type": "image", "id": "att_v2_committed", "sourcePath": "./shot.png"},
            {"type": "file", "id": "file-ignored", "name": "notes.txt"}
        ]);
        conn.execute(
            "INSERT INTO orchestration_events (sequence, event_type, command_id, payload_json) \
             VALUES (7, 'thread.message-sent', 'cmd-1', ?1)",
            params![json!({
                "threadId": "thread",
                "messageId": "msg",
                "role": "assistant",
                "attachments": committed,
            })
            .to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_command_receipts (command_id, status, result_sequence) \
             VALUES ('cmd-1', 'accepted', 7)",
            [],
        )
        .unwrap();
        let root = test_root("inline-replay");
        let attachments_dir = root.join("attachments");
        let replayed = stage_inline_message_images(
            &conn,
            "thread",
            "msg",
            "cmd-1",
            "",
            &attachments_dir,
        )
        .unwrap()
        .expect("accepted completion replays attachments");
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0]["id"], "att_v2_committed");
        assert_eq!(replayed[0]["type"], "image");

        conn.execute(
            "UPDATE orchestration_events SET command_id = 'other' WHERE sequence = 7",
            [],
        )
        .unwrap();
        let error = stage_inline_message_images(
            &conn,
            "thread",
            "msg",
            "cmd-1",
            "",
            &attachments_dir,
        )
        .unwrap_err();
        assert!(error.0.contains("The accepted assistant message event is unavailable."));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn thread_workspace_cwd_matches_upstream_worktree_and_chat_rules() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                workspace_root TEXT NOT NULL
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                env_mode TEXT,
                worktree_path TEXT,
                working_directory TEXT
            );
            INSERT INTO projection_projects VALUES ('proj', 'project', '/repo');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads VALUES \
             ('thread', 'proj', 'worktree', '/repo-wt', '/repo-wt/sub')",
            [],
        )
        .unwrap();
        assert_eq!(
            thread_workspace_cwd(&conn, "thread"),
            Some(PathBuf::from("/repo-wt/sub"))
        );
        conn.execute(
            "UPDATE projection_threads SET working_directory = '/elsewhere' WHERE thread_id='thread'",
            [],
        )
        .unwrap();
        assert_eq!(
            thread_workspace_cwd(&conn, "thread"),
            Some(PathBuf::from("/repo-wt"))
        );
        conn.execute(
            "UPDATE projection_threads SET env_mode='local', worktree_path=NULL, working_directory=NULL \
             WHERE thread_id='thread'",
            [],
        )
        .unwrap();
        assert_eq!(
            thread_workspace_cwd(&conn, "thread"),
            Some(PathBuf::from("/repo"))
        );
        conn.execute("UPDATE projection_projects SET kind='chat'", [])
            .unwrap();
        assert_eq!(thread_workspace_cwd(&conn, "thread"), None);
    }

    #[test]
    fn assistant_image_staging_and_claim_follow_principal() {
        use crate::attachments_http::{with_principal, ManagedAttachmentPrincipal};
        let root = test_root("principal");
        let bytes = sample_image_bytes();
        std::fs::write(root.join("photo.png"), &bytes).unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let source_roots = vec![root.clone()];
        let attachments_dir = root.join("attachments");
        let staged = with_principal(ManagedAttachmentPrincipal::session("session-a"), || {
            stage_assistant_image_attachments(
                &conn,
                &StageAssistantImageAttachmentsInput {
                    text: "![shot](./photo.png)",
                    thread_id: "principal-thread",
                    message_id: "principal-message",
                    command_id: "principal-complete",
                    cwd: &root,
                    source_roots: &source_roots,
                    additional_source_roots: None,
                    attachments_dir: &attachments_dir,
                    existing_attachments: &[],
                },
            )
            .expect("stage")
        });
        assert_eq!(staged.attachments.len(), 1);
        let attachment_id = staged.attachment_ids[0].clone();
        let owner: (String, String) = conn
            .query_row(
                "SELECT owner_kind, owner_id FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![attachment_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(owner, ("session".into(), "session-a".into()));
        with_principal(ManagedAttachmentPrincipal::session("session-b"), || {
            assert_eq!(
                crate::attachments_http::cancel_staged(
                    &conn,
                    &attachment_id,
                    "session",
                    "session-b",
                    "test-cancel",
                    "now",
                ),
                "not-found"
            );
        });
        with_principal(ManagedAttachmentPrincipal::local_loopback(), || {
            assert!(claim_assistant_image_attachments(
                &conn,
                "principal-complete",
                "principal-thread",
                "principal-message",
                &staged.attachments,
            )
            .is_err());
        });
        with_principal(ManagedAttachmentPrincipal::session("session-a"), || {
            claim_assistant_image_attachments(
                &conn,
                "principal-complete",
                "principal-thread",
                "principal-message",
                &staged.attachments,
            )
            .unwrap();
        });
        let state: String = conn
            .query_row(
                "SELECT state FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![attachment_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "claimed");
        let _ = std::fs::remove_dir_all(&root);
    }
}
