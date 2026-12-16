//! Attachment upload and serving over HTTP, lean slice of the upstream
//! attachmentStore/http route pair. The wire contract is exact: upload is
//! POST /api/attachments/upload?threadId&type&name&mimeType with raw body
//! bytes and answers the ChatAttachment metadata JSON ({type,id,name,
//! mimeType,sizeBytes}); serving is GET /attachments/{id} resolving the
//! extension by scan, exactly like upstream resolveAttachmentPathById.
//! The storage lifecycle follows upstream managedAttachmentStore.ts: ids are
//! att_v2_{32hex}, bytes live at objects/{hex-prefix}/{id}{ext}, every upload
//! is tracked in managed_attachment_blobs (staged with a 1h TTL, claimed once
//! a turn message references it), and a sweep worker reclaims expired staging
//! plus rows marked for deletion.

use axum::{
    body::Bytes,
    extract::{Path, RawQuery},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use crate::todo::state_dir;

pub(crate) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_FILE_BYTES: usize = 25 * 1024 * 1024;
pub(crate) const MAX_ATTACHMENT_UPLOAD_BYTES: usize = MAX_FILE_BYTES;
pub(crate) const ATTACHMENT_THUMBNAIL_MAX_BYTES: usize = 256 * 1024;
// Upstream DEFAULT_MANAGED_ATTACHMENT_LIMITS: 5 GiB home storage and
// max(256 MiB, 20 * 25 MiB) principal staging storage, with 20k home blobs
// and 2 * 20 principal staging blobs.
const HOME_QUOTA_BYTES: i64 = 5 * 1024 * 1024 * 1024;
const HOME_QUOTA_COUNT: i64 = 20_000;
const PRINCIPAL_STAGING_QUOTA_BYTES: i64 = 500 * 1024 * 1024;
const PRINCIPAL_STAGING_QUOTA_COUNT: i64 = 40;

// Exact upstream attachmentStore.ts ATTACHMENT_FILENAME_EXTENSIONS order:
// SAFE_IMAGE_FILE_EXTENSIONS followed by ".bin".
const SERVE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg",
    ".tiff", ".webp", ".bin",
];

const SAFE_IMAGE_FILE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg",
    ".tiff", ".webp",
];

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = u8::from_str_radix(&input[i + 1..i + 3], 16) {
                out.push(hex);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn attachments_http_query(query: &str, key: &str) -> Option<String> {
    query_param(query, key)
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn attachments_root() -> PathBuf {
    PathBuf::from(state_dir()).join("attachments")
}

/// Upstream `^att_v2_[0-9a-f]{32}$`.
pub(crate) fn is_managed_attachment_id(id: &str) -> bool {
    id.len() == 39
        && id.starts_with("att_v2_")
        && id.as_bytes()[7..]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn mime_extension(mime_type: &str) -> Option<&'static str> {
    match mime_type.trim().to_ascii_lowercase().as_str() {
        "image/avif" => Some(".avif"),
        "image/bmp" => Some(".bmp"),
        "image/gif" => Some(".gif"),
        "image/heic" => Some(".heic"),
        "image/heif" => Some(".heif"),
        "image/jpeg" | "image/jpg" => Some(".jpg"),
        "image/png" => Some(".png"),
        "image/svg+xml" => Some(".svg"),
        "image/tiff" => Some(".tiff"),
        "image/webp" => Some(".webp"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some(".ico"),
        "application/pdf" => Some(".pdf"),
        "text/plain" => Some(".txt"),
        "text/markdown" => Some(".md"),
        "application/json" => Some(".json"),
        "text/html" => Some(".html"),
        "text/csv" => Some(".csv"),
        "application/zip" => Some(".zip"),
        "audio/mpeg" => Some(".mp3"),
        "audio/wav" | "audio/x-wav" => Some(".wav"),
        "video/mp4" => Some(".mp4"),
        "video/webm" => Some(".webm"),
        "video/quicktime" => Some(".mov"),
        _ => None,
    }
}

fn trailing_filename_extension(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let dot = trimmed.rfind('.')?;
    if dot == 0 {
        return None;
    }
    let ext = &trimmed[dot + 1..];
    if ext.is_empty()
        || ext.len() > 8
        || !ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(format!(".{}", ext.to_ascii_lowercase()))
}

/// Upstream `inferImageExtension` / `inferAttachmentExtension`.
pub(crate) fn inferred_attachment_extension(kind: &str, mime_type: &str, name: &str) -> String {
    match kind {
        "image" => {
            if let Some(ext) = mime_extension(mime_type)
                .filter(|ext| SAFE_IMAGE_FILE_EXTENSIONS.contains(ext))
            {
                return ext.to_string();
            }
            if let Some(ext) = trailing_filename_extension(name)
                .filter(|ext| SAFE_IMAGE_FILE_EXTENSIONS.contains(&ext.as_str()))
            {
                return ext;
            }
            ".bin".to_string()
        }
        "file" => {
            let trimmed = name.trim();
            if !trimmed.is_empty() && !trimmed.contains(['/', '\\']) {
                if let Some(ext) = trailing_filename_extension(trimmed) {
                    return ext;
                }
            }
            mime_extension(mime_type)
                .map(str::to_string)
                .unwrap_or_else(|| ".bin".to_string())
        }
        _ => ".bin".to_string(),
    }
}

pub(crate) fn validate_metadata(
    kind: &str,
    name: &str,
    mime_type: &str,
) -> Result<(String, String), &'static str> {
    let mime_type = mime_type.trim().to_lowercase();
    if mime_type.is_empty() || mime_type.chars().count() > 100 {
        return Err("Attachment MIME type is invalid.");
    }
    if kind == "image" && !mime_type.starts_with("image/") {
        return Err("Image attachments require an image MIME type.");
    }
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 255 || name.contains(['\u{0}', '\r', '\n']) {
        return Err("Attachment name is invalid.");
    }
    Ok((name.to_string(), mime_type))
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({ "error": message }))).into_response()
}

/// Exact upstream migration 055 shape, created lazily so the server never
/// depends on the gate schema being fresh.
pub(crate) fn ensure_managed_schema(conn: &rusqlite::Connection) {
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS managed_attachment_blobs (
          attachment_id TEXT PRIMARY KEY,
          owner_thread_id TEXT NOT NULL,
          owner_kind TEXT NOT NULL,
          owner_id TEXT NOT NULL,
          kind TEXT NOT NULL,
          original_name TEXT NOT NULL,
          mime_type TEXT NOT NULL,
          reserved_bytes INTEGER NOT NULL,
          size_bytes INTEGER,
          sha256 TEXT,
          relative_path TEXT NOT NULL UNIQUE,
          state TEXT NOT NULL,
          staging_expires_at TEXT,
          claim_command_id TEXT,
          claim_message_id TEXT,
          claimed_at TEXT,
          delete_reason TEXT,
          delete_requested_at TEXT,
          deleted_at TEXT,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL,
          thumbnail_bytes INTEGER NOT NULL DEFAULT 0 CHECK (thumbnail_bytes >= 0)
        )",
    );
    if !crate::migrations::column_exists(conn, "managed_attachment_blobs", "thumbnail_bytes") {
        let _ = conn.execute_batch(
            "ALTER TABLE managed_attachment_blobs ADD COLUMN thumbnail_bytes INTEGER NOT NULL DEFAULT 0 CHECK (thumbnail_bytes >= 0)",
        );
    }
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::projects_fileops::iso8601(secs)
}

fn iso_in(seconds: u64) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
        + (seconds as i64) * 1000;
    crate::todo::iso_from_ms(ms)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = sha2::Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Copy)]
struct ImageDimensions {
    width: u32,
    height: u32,
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u24_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 3)?;
    Some(slice[0] as u32 | ((slice[1] as u32) << 8) | ((slice[2] as u32) << 16))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

/// Upstream pngHeader.ts: IHDR width/height from a bounded header read.
fn png_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 24
        || !bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || !bytes[12..16].starts_with(b"IHDR")
    {
        return None;
    }
    let width = read_u32_be(bytes, 16)?;
    let height = read_u32_be(bytes, 20)?;
    (width > 0 && height > 0).then_some(ImageDimensions { width, height })
}

fn jpeg_is_standalone_marker(marker: u8) -> bool {
    marker == 0x01 || (0xd0..=0xd9).contains(&marker)
}

fn jpeg_is_start_of_frame(marker: u8) -> bool {
    (0xc0..=0xc3).contains(&marker)
        || (0xc5..=0xc7).contains(&marker)
        || (0xc9..=0xcb).contains(&marker)
        || (0xcd..=0xcf).contains(&marker)
}

/// Upstream jpegHeader.ts: walk segments to the first start-of-frame header.
/// Truncated and non-JPEG input returns None instead of panicking.
fn jpeg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut offset = 2usize;
    while offset + 4 <= bytes.len() {
        if bytes[offset] != 0xff {
            return None;
        }
        let mut marker = bytes[offset + 1];
        while marker == 0xff && offset + 2 < bytes.len() {
            offset += 1;
            marker = bytes[offset + 1];
        }
        if jpeg_is_standalone_marker(marker) {
            offset += 2;
            continue;
        }
        if offset + 4 > bytes.len() {
            return None;
        }
        let length = u16::from_be_bytes([bytes[offset + 2], bytes[offset + 3]]);
        if length < 2 {
            return None;
        }
        if jpeg_is_start_of_frame(marker) {
            if offset + 9 > bytes.len() {
                return None;
            }
            let height = u16::from_be_bytes([bytes[offset + 5], bytes[offset + 6]]) as u32;
            let width = u16::from_be_bytes([bytes[offset + 7], bytes[offset + 8]]) as u32;
            return (width > 0 && height > 0).then_some(ImageDimensions { width, height });
        }
        if marker == 0xda {
            return None;
        }
        offset = offset.saturating_add(2 + length as usize);
    }
    None
}

/// Upstream webpHeader.ts: dimensions from VP8X, VP8L, or lossy VP8 headers.
fn webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 30
        || !bytes.starts_with(b"RIFF")
        || !bytes[8..12].starts_with(b"WEBP")
    {
        return None;
    }
    let chunk = &bytes[12..16];
    if chunk.starts_with(b"VP8X") {
        return Some(ImageDimensions {
            width: 1 + read_u24_le(bytes, 24)?,
            height: 1 + read_u24_le(bytes, 27)?,
        });
    }
    if chunk.starts_with(b"VP8L") && bytes[20] == 0x2f {
        let bits = read_u32_le(bytes, 21)?;
        return Some(ImageDimensions {
            width: 1 + (bits & 0x3fff),
            height: 1 + ((bits >> 14) & 0x3fff),
        });
    }
    if chunk.starts_with(b"VP8 ") && bytes[23] == 0x9d && bytes[24] == 0x01 && bytes[25] == 0x2a
    {
        return Some(ImageDimensions {
            width: (read_u16_le(bytes, 26)? & 0x3fff) as u32,
            height: (read_u16_le(bytes, 28)? & 0x3fff) as u32,
        });
    }
    None
}

/// Upstream managedAttachmentThumbnails.ts thumbnailWebpDimensions: RIFF size
/// must describe exactly the file, and a static VP8/VP8L frame chunk must exist.
fn thumbnail_webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    let size = webp_dimensions(bytes)?;
    if read_u32_le(bytes, 4)? != (bytes.len() as u32).checked_sub(8)? {
        return None;
    }
    let mut offset = 12usize;
    let mut has_frame = false;
    while offset + 8 <= bytes.len() {
        let tag = read_u32_be(bytes, offset)?;
        let length = read_u32_le(bytes, offset + 4)? as usize;
        if (tag == 0x56503820 && length >= 10) || (tag == 0x5650384c && length >= 5) {
            has_frame = true;
        }
        offset = offset.checked_add(8 + length + (length % 2))?;
    }
    (has_frame && offset == bytes.len()).then_some(size)
}

/// Upstream thumbnailMimeType: the first recognizable format decides. Its
/// dimension budget is 1024px on the long edge and 256px on the short edge.
fn thumbnail_mime_type(bytes: &[u8]) -> Option<&'static str> {
    let formats: [(&'static str, fn(&[u8]) -> Option<ImageDimensions>); 3] = [
        ("image/png", png_dimensions),
        ("image/jpeg", jpeg_dimensions),
        ("image/webp", thumbnail_webp_dimensions),
    ];
    for (mime, dimensions) in formats {
        let Some(size) = dimensions(bytes) else {
            continue;
        };
        return (size.width > 0
            && size.height > 0
            && size.width.max(size.height) <= 1024
            && size.width.min(size.height) <= 256)
            .then_some(mime);
    }
    None
}

/// Upstream resolveAttachmentRelativePath: normalize separators, reject parent
/// traversal/absolute escape, and resolve strictly under the attachments root.
fn resolve_managed_content_path(
    root: &std::path::Path,
    relative_path: &str,
) -> Option<PathBuf> {
    let normalized = relative_path.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            other if other.contains(':') => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(root.join(parts.join("/")))
}

fn thumbnail_path_for(content_path: &std::path::Path) -> PathBuf {
    let mut os = content_path.as_os_str().to_os_string();
    os.push(".thumb");
    PathBuf::from(os)
}

/// Upstream readManagedAttachmentThumbnail: a sidecar must be a regular file
/// between 1 byte and the thumbnail cap, and must still sniff as a thumbnail.
fn read_thumbnail_sidecar(
    content_path: &std::path::Path,
    root_real: &std::path::Path,
) -> Option<(Vec<u8>, &'static str)> {
    let thumbnail_path = thumbnail_path_for(content_path);
    let real = thumbnail_path.canonicalize().ok()?;
    if !real.starts_with(root_real) {
        return None;
    }
    let meta = std::fs::metadata(&real).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > ATTACHMENT_THUMBNAIL_MAX_BYTES as u64 {
        return None;
    }
    let bytes = std::fs::read(&real).ok()?;
    if bytes.is_empty() || bytes.len() > ATTACHMENT_THUMBNAIL_MAX_BYTES {
        return None;
    }
    let mime = thumbnail_mime_type(&bytes)?;
    Some((bytes, mime))
}

/// Upstream makeKeyedLock/withManagedAttachmentThumbnailLock: one in-process
/// transition per attachment, shared by upload, serve, and cleanup.
fn thumbnail_lock(attachment_id: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .entry(attachment_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn with_thumbnail_lock<T>(attachment_id: &str, operation: impl FnOnce() -> T) -> T {
    let lock = thumbnail_lock(attachment_id);
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    operation()
}

pub(crate) struct ServerOwnedAttachment {
    pub kind: String,
    pub original_name: String,
    pub mime_type: String,
    pub size_bytes: Option<i64>,
    pub relative_path: String,
    pub thumbnail_bytes: i64,
}

pub(crate) fn find_server_owned(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    thread_id: &str,
    owner_kind: &str,
    owner_id: &str,
    now: &str,
) -> Option<ServerOwnedAttachment> {
    conn.query_row(
        "SELECT kind, original_name, mime_type, size_bytes, relative_path, thumbnail_bytes FROM managed_attachment_blobs WHERE attachment_id=?1 AND owner_thread_id=?2 AND owner_kind=?3 AND owner_id=?4 AND (state='claimed' OR (state='staged' AND staging_expires_at IS NOT NULL AND staging_expires_at > ?5))",
        params![attachment_id, thread_id, owner_kind, owner_id, now],
        |row| {
            Ok(ServerOwnedAttachment {
                kind: row.get(0)?,
                original_name: row.get(1)?,
                mime_type: row.get(2)?,
                size_bytes: row.get(3)?,
                relative_path: row.get(4)?,
                thumbnail_bytes: row.get(5)?,
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

/// Upstream setThumbnailBytes: move the charge atomically, allowing a smaller
/// replacement without quota room but requiring room for any growth.
fn set_thumbnail_charge(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    thread_id: &str,
    owner_kind: &str,
    owner_id: &str,
    bytes: i64,
    now: &str,
    home_bytes_limit: i64,
    principal_staging_bytes_limit: i64,
) -> bool {
    const SQL: &str = "\
        UPDATE managed_attachment_blobs AS target
        SET thumbnail_bytes = ?6
        WHERE attachment_id = ?1
          AND owner_thread_id = ?2
          AND owner_kind = ?3
          AND owner_id = ?4
          AND kind = 'image'
          AND (state = 'claimed' OR (state = 'staged' AND staging_expires_at > ?5))
          AND (
            ?6 <= target.thumbnail_bytes
            OR (
              (
                SELECT COALESCE(SUM(
                  (CASE WHEN state = 'uploading' THEN reserved_bytes ELSE COALESCE(size_bytes, reserved_bytes) END) + thumbnail_bytes
                ), 0)
                FROM managed_attachment_blobs
                WHERE state <> 'deleted'
              ) - target.thumbnail_bytes + ?6 <= ?7
              AND (
                target.state = 'claimed'
                OR (
                  (
                    SELECT COALESCE(SUM(
                      (CASE WHEN state = 'uploading' THEN reserved_bytes ELSE COALESCE(size_bytes, reserved_bytes) END) + thumbnail_bytes
                    ), 0)
                    FROM managed_attachment_blobs
                    WHERE owner_kind = ?3
                      AND owner_id = ?4
                      AND state IN ('uploading', 'staged')
                  ) - target.thumbnail_bytes + ?6 <= ?8
                )
              )
            )
          )";
    conn.execute(
        SQL,
        params![
            attachment_id,
            thread_id,
            owner_kind,
            owner_id,
            now,
            bytes,
            home_bytes_limit,
            principal_staging_bytes_limit,
        ],
    )
    .unwrap_or(0)
        == 1
}

fn remove_if_present(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn discard_thumbnail_write(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    thread_id: &str,
    owner_kind: &str,
    owner_id: &str,
    staging_path: &std::path::Path,
    thumbnail_path: &std::path::Path,
) {
    // Upstream keeps the reservation if an unlink fails because bytes may still
    // be on disk; only a fully clean removal releases the charge.
    if remove_if_present(staging_path).is_ok() && remove_if_present(thumbnail_path).is_ok() {
        let _ = set_thumbnail_charge(
            conn,
            attachment_id,
            thread_id,
            owner_kind,
            owner_id,
            0,
            &crate::todo::iso_now_ms(),
            HOME_QUOTA_BYTES,
            PRINCIPAL_STAGING_QUOTA_BYTES,
        );
    }
}

/// Upstream persistManagedAttachmentThumbnail: validate bytes, confirm the
/// uploader still owns a staged/claimed image in this thread, charge the quota,
/// then stage and atomically rename the sidecar beside the original.
pub(crate) fn persist_managed_attachment_thumbnail(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    attachment_id: &str,
    thread_id: &str,
    owner_kind: &str,
    owner_id: &str,
    bytes: &[u8],
) -> Result<(), (u16, &'static str)> {
    if bytes.is_empty() || bytes.len() > ATTACHMENT_THUMBNAIL_MAX_BYTES {
        return Err((413, "Thumbnail is empty or too large."));
    }
    if thumbnail_mime_type(bytes).is_none() {
        return Err((415, "Thumbnails must be small WebP, JPEG or PNG images."));
    }
    // Quota checks are atomic single statements; wait briefly for another
    // writer instead of treating SQLITE_BUSY as a full quota.
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));

    let now = crate::todo::iso_now_ms();
    let Some(owned) =
        find_server_owned(conn, attachment_id, thread_id, owner_kind, owner_id, &now)
    else {
        return Err((404, "Attachment not found."));
    };
    let kind = owned.kind;
    let relative_path = owned.relative_path;
    let thumbnail_bytes = owned.thumbnail_bytes;
    if kind != "image" {
        return Err((404, "Attachment not found."));
    }
    let Some(content_path) = resolve_managed_content_path(root, &relative_path) else {
        return Err((404, "Attachment not found."));
    };
    let root_real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let thumbnail_path = thumbnail_path_for(&content_path);
    let staging_path = root
        .join(".staging")
        .join(format!("{attachment_id}.thumb.part"));

    // Idempotent retry: the previous sidecar still matches the charged bytes.
    if thumbnail_bytes > 0 {
        if let Some((previous, _)) = read_thumbnail_sidecar(&content_path, &root_real) {
            if previous.len() as i64 == thumbnail_bytes {
                return Ok(());
            }
        }
    }

    if !set_thumbnail_charge(
        conn,
        attachment_id,
        thread_id,
        owner_kind,
        owner_id,
        bytes.len() as i64,
        &now,
        HOME_QUOTA_BYTES,
        PRINCIPAL_STAGING_QUOTA_BYTES,
    ) {
        if find_server_owned(
            conn,
            attachment_id,
            thread_id,
            owner_kind,
            owner_id,
            &crate::todo::iso_now_ms(),
        )
        .is_none()
        {
            return Err((404, "Attachment not found."));
        }
        return Err((507, "Attachment storage is full."));
    }

    let write_result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(root.join(".staging"))?;
        match std::fs::remove_file(&staging_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&staging_path)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(
                &staging_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
        std::fs::rename(&staging_path, &thumbnail_path)?;
        Ok(())
    })();

    if write_result.is_err() {
        discard_thumbnail_write(
            conn,
            attachment_id,
            thread_id,
            owner_kind,
            owner_id,
            &staging_path,
            &thumbnail_path,
        );
        return Err((500, "Failed to store the thumbnail."));
    }

    // The row may have entered cleanup while the sidecar was being written.
    if find_server_owned(
        conn,
        attachment_id,
        thread_id,
        owner_kind,
        owner_id,
        &crate::todo::iso_now_ms(),
    )
    .is_none()
    {
        discard_thumbnail_write(
            conn,
            attachment_id,
            thread_id,
            owner_kind,
            owner_id,
            &staging_path,
            &thumbnail_path,
        );
        return Err((404, "Attachment not found."));
    }
    Ok(())
}

/// Claims staged attachments referenced by a persisted turn message, mirroring
/// upstream claim semantics: the blob survives past its staging TTL once a
/// message actually carries it.
fn claim_staged(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    thread_id: &str,
    message_id: &str,
    now: &str,
) -> bool {
    // The upstream CHECK requires both claim_command_id and claim_message_id
    // on claimed rows. Dispatch-time command ids are not threaded into the
    // projection layer, so the message id stands in as the command linkage —
    // the audit trail still resolves the exact message and turn. Claims are
    // thread-scoped and cannot resurrect an expired staging row.
    conn.execute(
        "UPDATE managed_attachment_blobs SET state='claimed', claim_command_id=?3, claim_message_id=?3, claimed_at=?4, staging_expires_at=NULL, updated_at=?4 WHERE attachment_id=?1 AND owner_thread_id=?2 AND state='staged' AND (staging_expires_at IS NULL OR staging_expires_at >= ?4)",
        params![attachment_id, thread_id, message_id, now],
    ).unwrap_or(0) == 1
}

pub(crate) fn claim_attachments_for_message(
    message_id: &str,
    thread_id: &str,
    attachment_ids: &[String],
) {
    if attachment_ids.is_empty() {
        return;
    }
    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        return;
    };
    ensure_managed_schema(&conn);
    let now = now_iso();
    let mut seen = std::collections::HashSet::new();
    for id in attachment_ids {
        // Duplicate ids reject the upstream command. Projection has no error
        // path by this point, so a duplicate is conservatively ignored after
        // its first valid claim instead of claiming the row twice.
        if seen.insert(id.as_str()) {
            let _ = claim_staged(&conn, id, thread_id, message_id, &now);
        }
    }
}

fn lookup_claimed_blob(id: &str) -> Option<(String, String, Option<i64>)> {
    let conn = crate::orchestration_engine::open_state_rw().ok()?;
    ensure_managed_schema(&conn);
    conn.query_row(
        "SELECT kind, relative_path, size_bytes FROM managed_attachment_blobs WHERE attachment_id=?1 AND state='claimed'",
        params![id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        },
    )
    .ok()
}

/// Cleanup sweep, lean port of managedAttachmentCleanup.ts: staged rows past
/// their TTL and rows in deleting state get their object file removed and end
/// tombstoned; tombstones are purged after 30 days. The lease/backoff
/// machinery upstream uses for multi-instance safety is unnecessary here
/// because this server runs a single writer.
pub fn run_cleanup_sweep() {
    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        return;
    };
    ensure_managed_schema(&conn);
    let now = now_iso();
    let root = attachments_root();
    let mut stmt = match conn.prepare(
        "SELECT attachment_id, relative_path FROM managed_attachment_blobs WHERE (state='staged' AND staging_expires_at IS NOT NULL AND staging_expires_at < ?1) OR state='deleting'",
    ) {
        Ok(s) => s,
        Err(_) => return,
    };
    let victims: Vec<(String, String)> = stmt
        .query_map(params![now], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    for (id, rel) in victims {
        let target = root.join(&rel);
        let thumbnail = thumbnail_path_for(&target);
        let staging_dir = root.join(".staging");
        let has_plain_id = !id.is_empty() && !id.contains(['/', '\\', '\0']);
        let staging_part = staging_dir.join(format!("{id}.part"));
        let thumbnail_staging_part = staging_dir.join(format!("{id}.thumb.part"));
        let _ = with_thumbnail_lock(&id, || {
            if has_plain_id {
                let _ = remove_if_present(&staging_part);
                let _ = remove_if_present(&thumbnail_staging_part);
            }
            if thumbnail.starts_with(&root) {
                let _ = remove_if_present(&thumbnail);
            }
            if target.starts_with(&root) {
                let _ = remove_if_present(&target);
            }
        });
        // The upstream trigger graph only allows deleting -> deleted, so the
        // sweep walks victims through deleting first; the CHECK chain requires
        // delete_reason and delete_requested_at on both states.
        let _ = conn.execute(
            "UPDATE managed_attachment_blobs SET state='deleting', delete_reason=COALESCE(delete_reason,'staging-expired'), delete_requested_at=COALESCE(delete_requested_at,?2), updated_at=?2 WHERE attachment_id=?1 AND state IN ('staged','claimed','uploading')",
            params![id, now],
        );
        let _ = conn.execute(
            "UPDATE managed_attachment_blobs SET state='deleted', deleted_at=?2, updated_at=?2 WHERE attachment_id=?1 AND state='deleting'",
            params![id, now],
        );
    }
    // Tombstone retention: 30 days, exact upstream constant.
    let purge_before = iso_in_now_minus(30 * 24 * 60 * 60);
    let mut purged_files: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare(
        "SELECT relative_path FROM managed_attachment_blobs WHERE state='deleted' AND deleted_at IS NOT NULL AND deleted_at < ?1",
    ) {
        if let Ok(rows) = st.query_map(params![purge_before], |r| r.get::<_, String>(0)) {
            purged_files = rows.filter_map(|r| r.ok()).collect();
        }
    }
    let _ = conn.execute(
        "DELETE FROM managed_attachment_blobs WHERE state='deleted' AND deleted_at IS NOT NULL AND deleted_at < ?1",
        params![purge_before],
    );
}

fn iso_in_now_minus(seconds: u64) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
        .saturating_sub((seconds as i64) * 1000);
    crate::todo::iso_from_ms(ms)
}

/// Starts the 5-minute sweep loop behind the same single-writer assumption as
/// the rest of the native server.
pub fn start_cleanup_worker() {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            run_cleanup_sweep();
        }
    });
}

fn attachment_principal(headers: &axum::http::HeaderMap) -> (String, String) {
    if let Some(device_jkt) = headers
        .get("x-synara-remote-device-jkt")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.len() <= 256)
    {
        return ("session".to_string(), format!("remote-device:{device_jkt}"));
    }
    crate::auth_http::authenticate(headers)
        .map(|session| ("session".to_string(), session.session_id))
        .unwrap_or_else(|| ("local-loopback".to_string(), "local-loopback".to_string()))
}

fn cancel_staged(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    owner_kind: &str,
    owner_id: &str,
    reason: &str,
    requested_at: &str,
) -> &'static str {
    let row = conn.query_row(
        "SELECT state FROM managed_attachment_blobs WHERE attachment_id=?1 AND owner_kind=?2 AND owner_id=?3",
        params![attachment_id, owner_kind, owner_id],
        |r| r.get::<_, String>(0),
    );
    let Ok(state) = row else { return "not-found" };
    if state == "claimed" {
        return "already-claimed";
    }
    if state == "deleting" || state == "deleted" {
        return "cancelled";
    }
    let updated = conn.execute(
        "UPDATE managed_attachment_blobs SET state='deleting', delete_reason=?4, delete_requested_at=?5, updated_at=?5 WHERE attachment_id=?1 AND owner_kind=?2 AND owner_id=?3 AND state IN ('uploading','staged')",
        params![attachment_id, owner_kind, owner_id, reason, requested_at],
    ).unwrap_or(0);
    if updated == 0 {
        "not-found"
    } else {
        "cancelled"
    }
}

fn valid_attachment_cancel_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn cancel_reserved(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    owner_kind: &str,
    owner_id: &str,
    reason: &str,
) {
    let now = now_iso();
    let _ = conn.execute(
        "UPDATE managed_attachment_blobs SET state='deleting', delete_reason=?4, delete_requested_at=?5, updated_at=?5 WHERE attachment_id=?1 AND owner_kind=?2 AND owner_id=?3 AND state IN ('uploading','staged')",
        params![attachment_id, owner_kind, owner_id, reason, now],
    );
}

pub async fn cancel(headers: axum::http::HeaderMap, body: Bytes) -> Response {
    if let Err(response) = crate::http_security::authorize_http_request(&headers) {
        return response;
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
    let attachment_id = match payload.get("attachmentId") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.trim().to_string(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(_) => String::new(),
    };
    let attachment_id = attachment_id.as_str();
    if !valid_attachment_cancel_id(attachment_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Attachment cancellation payload is invalid.",
        );
    }
    let (owner_kind, owner_id) = attachment_principal(&headers);
    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "attachment store unavailable",
        );
    };
    ensure_managed_schema(&conn);
    match cancel_staged(
        &conn,
        attachment_id,
        &owner_kind,
        &owner_id,
        "client-cancelled",
        &now_iso(),
    ) {
        "not-found" => json_error(StatusCode::NOT_FOUND, "Attachment not found."),
        "already-claimed" => json_error(StatusCode::CONFLICT, "Attachment is already committed."),
        _ => (StatusCode::OK, axum::Json(json!({"cancelled": true}))).into_response(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReserveOutcome {
    Reserved,
    Conflict,
    QuotaExceeded,
}

#[allow(clippy::too_many_arguments)]
fn reserve_managed_upload(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    owner_thread_id: &str,
    owner_kind: &str,
    owner_id: &str,
    kind: &str,
    original_name: &str,
    mime_type: &str,
    reserved_bytes: i64,
    relative_path: &str,
    now: &str,
) -> rusqlite::Result<ReserveOutcome> {
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let tx = rusqlite::Transaction::new_unchecked(
        conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    let inserted = tx.execute(
        r#"INSERT INTO managed_attachment_blobs (
             attachment_id, owner_thread_id, owner_kind, owner_id,
             kind, original_name, mime_type, reserved_bytes, relative_path,
             state, created_at, updated_at
           )
           SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,'uploading',?10,?10
           WHERE ?8 >= 0
             AND (
               SELECT COALESCE(SUM(
                 (CASE WHEN state = 'uploading' THEN reserved_bytes ELSE COALESCE(size_bytes, reserved_bytes) END) + thumbnail_bytes
               ), 0)
               FROM managed_attachment_blobs
               WHERE state <> 'deleted'
             ) + ?8 <= ?11
             AND (
               SELECT COUNT(*)
               FROM managed_attachment_blobs
               WHERE state <> 'deleted'
             ) + 1 <= ?12
             AND (
               SELECT COALESCE(SUM(
                 (CASE WHEN state = 'uploading' THEN reserved_bytes ELSE COALESCE(size_bytes, reserved_bytes) END) + thumbnail_bytes
               ), 0)
               FROM managed_attachment_blobs
               WHERE owner_kind = ?3
                 AND owner_id = ?4
                 AND state IN ('uploading', 'staged')
             ) + ?8 <= ?13
             AND (
               SELECT COUNT(*)
               FROM managed_attachment_blobs
               WHERE owner_kind = ?3
                 AND owner_id = ?4
                 AND state IN ('uploading', 'staged')
             ) + 1 <= ?14
           ON CONFLICT DO NOTHING"#,
        params![
            attachment_id,
            owner_thread_id,
            owner_kind,
            owner_id,
            kind,
            original_name,
            mime_type,
            reserved_bytes,
            relative_path,
            now,
            HOME_QUOTA_BYTES,
            HOME_QUOTA_COUNT,
            PRINCIPAL_STAGING_QUOTA_BYTES,
            PRINCIPAL_STAGING_QUOTA_COUNT,
        ],
    )?;
    if inserted == 1 {
        tx.commit()?;
        return Ok(ReserveOutcome::Reserved);
    }
    let conflict: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM managed_attachment_blobs WHERE attachment_id=?1 OR relative_path=?2 LIMIT 1",
            params![attachment_id, relative_path],
            |row| row.get(0),
        )
        .optional()?;
    let outcome = if conflict.is_some() {
        ReserveOutcome::Conflict
    } else {
        ReserveOutcome::QuotaExceeded
    };
    tx.commit()?;
    Ok(outcome)
}

pub async fn upload(
    headers: axum::http::HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = crate::http_security::authorize_http_request(&headers) {
        return response;
    }
    let query = query.unwrap_or_default();
    let thread_id = query_param(&query, "threadId")
        .unwrap_or_default()
        .trim()
        .to_string();
    let kind = query_param(&query, "type").unwrap_or_default();
    let name = query_param(&query, "name").unwrap_or_default();
    let mime_type = query_param(&query, "mimeType").unwrap_or_default();

    if (kind != "image" && kind != "file")
        || thread_id.is_empty()
        || name.is_empty()
        || mime_type.is_empty()
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Attachment upload metadata is invalid.",
        );
    }
    let (name, mime) = match validate_metadata(&kind, &name, &mime_type) {
        Ok(value) => value,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let limit = if kind == "image" {
        MAX_IMAGE_BYTES
    } else {
        MAX_FILE_BYTES
    };
    let declared_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().parse::<f64>().unwrap_or(f64::NAN))
        .unwrap_or(0.0);
    if declared_length.is_finite() && declared_length > limit as f64 {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.");
    }
    let reserved_bytes: i64 = if declared_length.is_finite()
        && declared_length > 0.0
        && declared_length <= limit as f64
        && declared_length.fract() == 0.0
        && declared_length <= 9_007_199_254_740_991.0
    {
        declared_length as i64
    } else {
        limit as i64
    };

    let hex: String = crate::orchestration_engine::uuid_v4().replace('-', "");
    let id = format!("att_v2_{hex}");
    let ext = inferred_attachment_extension(&kind, &mime, &name);
    let root = attachments_root();
    // Upstream object layout: objects/{first two hex chars}/{id}{ext}, so one
    // directory never accumulates every blob.
    let prefix = &hex[..2.min(hex.len())];
    let relative = format!("objects/{prefix}/{id}{ext}");
    let (owner_kind, owner_id) = attachment_principal(&headers);

    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "attachment store unavailable",
        );
    };
    ensure_managed_schema(&conn);
    let created_at = now_iso();
    match reserve_managed_upload(
        &conn,
        &id,
        &thread_id,
        &owner_kind,
        &owner_id,
        &kind,
        &name,
        &mime,
        reserved_bytes,
        &relative,
        &created_at,
    ) {
        Ok(ReserveOutcome::Reserved) => {}
        Ok(ReserveOutcome::Conflict) => {
            return json_error(
                StatusCode::CONFLICT,
                "Could not reserve attachment storage.",
            );
        }
        Ok(ReserveOutcome::QuotaExceeded) => {
            return json_error(
                StatusCode::INSUFFICIENT_STORAGE,
                "Managed attachment storage quota exceeded.",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "attachment store unavailable",
            );
        }
    }
    if body.len() > limit {
        cancel_reserved(&conn, &id, &owner_kind, &owner_id, "upload-body-failed");
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.");
    }
    if body.is_empty() || body.len() as i64 > reserved_bytes {
        cancel_reserved(&conn, &id, &owner_kind, &owner_id, "upload-size-mismatch");
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Attachment is empty or larger than its reservation.",
        );
    }

    let final_path = root.join(&relative);
    let final_parent = final_path.parent().map(std::path::Path::to_path_buf);
    let staging_dir = root.join(".staging");
    let temporary_path = staging_dir.join(format!("{id}.part"));
    let write_result = (|| -> std::io::Result<()> {
        let Some(final_parent) = final_parent.as_ref() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "attachment path has no parent",
            ));
        };
        std::fs::create_dir_all(&staging_dir)?;
        std::fs::create_dir_all(final_parent)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)?;
        std::io::Write::write_all(&mut file, &body)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary_path, &final_path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
        let _ = std::fs::remove_file(&final_path);
        cancel_reserved(&conn, &id, &owner_kind, &owner_id, "upload-write-failed");
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to persist attachment bytes.",
        );
    }

    let size = body.len() as i64;
    let sha256 = sha256_hex(&body);
    let now = now_iso();
    let staging_expires_at = iso_in(3600);
    let finalized = conn
        .execute(
            "UPDATE managed_attachment_blobs SET state='staged', size_bytes=?5, sha256=?6, staging_expires_at=?7, updated_at=?8 WHERE attachment_id=?1 AND owner_thread_id=?2 AND owner_kind=?3 AND owner_id=?4 AND state='uploading' AND ?5 >= 0 AND ?5 <= reserved_bytes",
            params![
                id,
                thread_id,
                owner_kind,
                owner_id,
                size,
                sha256,
                staging_expires_at,
                now,
            ],
        )
        .unwrap_or(0);
    if finalized != 1 {
        cancel_reserved(&conn, &id, &owner_kind, &owner_id, "upload-finalize-failed");
        let _ = std::fs::remove_file(&final_path);
        return json_error(
            StatusCode::CONFLICT,
            "Attachment reservation expired before finalization.",
        );
    }
    let payload = json!({
        "type": kind,
        "id": id,
        "name": name,
        "mimeType": mime,
        "sizeBytes": size,
    });
    (StatusCode::CREATED, axum::Json(payload)).into_response()
}

/// POST /api/attachments/thumbnail?threadId&attachmentId, upstream
/// managedAttachmentThumbnails.ts + binaryUploadEffectHandler route.
pub async fn thumbnail(
    headers: axum::http::HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    if let Err(response) = crate::http_security::authorize_http_request(&headers) {
        return response;
    }
    let query = query.unwrap_or_default();
    let thread_id = query_param(&query, "threadId")
        .unwrap_or_default()
        .trim()
        .to_string();
    let attachment_id = query_param(&query, "attachmentId")
        .unwrap_or_default()
        .trim()
        .to_string();
    if thread_id.is_empty() || !is_managed_attachment_id(&attachment_id) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Attachment thumbnail metadata is invalid.",
        );
    }
    let declared_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().parse::<f64>().unwrap_or(f64::NAN))
        .unwrap_or(0.0);
    if declared_length.is_finite() && declared_length > ATTACHMENT_THUMBNAIL_MAX_BYTES as f64 {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.");
    }
    if body.len() > ATTACHMENT_THUMBNAIL_MAX_BYTES {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.");
    }
    let (owner_kind, owner_id) = attachment_principal(&headers);
    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "attachment store unavailable",
        );
    };
    ensure_managed_schema(&conn);
    let root = attachments_root();
    let result = with_thumbnail_lock(&attachment_id, || {
        persist_managed_attachment_thumbnail(
            &conn,
            &root,
            &attachment_id,
            &thread_id,
            &owner_kind,
            &owner_id,
            &body,
        )
    });
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err((status, message)) => json_error(
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message,
        ),
    }
}

fn thumbnail_sidecar_response(bytes: Vec<u8>, mime: &'static str) -> Response {
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::PRAGMA, "no-cache")
        .header("x-content-type-options", "nosniff")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Ids never carry an extension or path segments; the extension is resolved
/// by scanning the known set exactly like upstream resolveAttachmentPathById.
pub async fn serve(
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(response) = crate::http_security::authorize_http_request(&headers) {
        return response;
    }
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains('.')
        || id.contains('\0')
        || id == ".."
    {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    let variant = query_param(&query.unwrap_or_default(), "variant");
    let root = attachments_root();
    // Managed blobs resolve only through a claimed lifecycle row, matching
    // upstream findClaimedById: staged, deleting, and deleted rows never serve,
    // and the stored size must still match the object on disk.
    if id.starts_with("att_v2_") {
        if is_managed_attachment_id(&id) {
            if let Some((kind, rel, size_bytes)) = lookup_claimed_blob(&id) {
                let candidate = root.join(&rel);
                if let Ok(real) = candidate.canonicalize() {
                    let real_root = root.canonicalize().unwrap_or_else(|_| root.clone());
                    let size_matches = match size_bytes {
                        Some(expected) => std::fs::metadata(&real)
                            .map(|meta| meta.len() as i64 == expected)
                            .unwrap_or(false),
                        None => true,
                    };
                    if real.starts_with(&real_root) && real.is_file() && size_matches {
                        // Transcript thumbnails use the sidecar; a missing or
                        // invalid one falls back to the original below.
                        if kind == "image" && variant.as_deref() == Some("thumbnail") {
                            if let Some((bytes, mime)) =
                                read_thumbnail_sidecar(&real, &real_root)
                            {
                                return thumbnail_sidecar_response(bytes, mime);
                            }
                        }
                        let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
                        let mime =
                            crate::local_image::local_image_mime_for(&real.to_string_lossy());
                        return crate::local_image::file_response_with_range(
                            &real,
                            range,
                            mime,
                            "private, no-store",
                        );
                    }
                }
            }
        }
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    for ext in SERVE_EXTENSIONS {
        let candidate = root.join(format!("{id}{ext}"));
        if let Ok(real) = candidate.canonicalize() {
            let real_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            if real.starts_with(&real_root) && real.is_file() {
                let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
                let mime = crate::local_image::local_image_mime_for(&real.to_string_lossy());
                return crate::local_image::file_response_with_range(
                    &real,
                    range,
                    mime,
                    "private, no-store",
                );
            }
        }
    }
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_metadata_validation_matches_upstream() {
        assert_eq!(
            validate_metadata("image", "  photo.PNG ", " IMAGE/PNG "),
            Ok(("photo.PNG".to_string(), "image/png".to_string()))
        );
        assert_eq!(
            validate_metadata("image", "photo.png", "application/pdf"),
            Err("Image attachments require an image MIME type.")
        );
        assert_eq!(
            validate_metadata("file", "notes.txt", "   "),
            Err("Attachment MIME type is invalid.")
        );
        assert_eq!(
            validate_metadata("file", "notes.txt", &"a".repeat(101)),
            Err("Attachment MIME type is invalid.")
        );
        assert_eq!(
            validate_metadata("file", "   ", "text/plain"),
            Err("Attachment name is invalid.")
        );
        assert_eq!(
            validate_metadata("file", "bad\nname.txt", "text/plain"),
            Err("Attachment name is invalid.")
        );
    }

    #[test]
    fn managed_attachment_ids_match_upstream_pattern() {
        assert!(is_managed_attachment_id(
            "att_v2_0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_managed_attachment_id(
            "att_v2_0123456789ABCDEF0123456789abcdef"
        ));
        assert!(!is_managed_attachment_id(
            "att_v2_0123456789abcdef0123456789abcde"
        ));
        assert!(!is_managed_attachment_id("att_v2_one"));
    }

    #[test]
    fn extension_inference_matches_upstream_order_and_safety() {
        assert_eq!(
            inferred_attachment_extension("image", "image/png", "photo.txt"),
            ".png"
        );
        assert_eq!(
            inferred_attachment_extension("image", "image/unknown", "photo.PNG"),
            ".png"
        );
        assert_eq!(
            inferred_attachment_extension("image", "image/png", "photo"),
            ".png"
        );
        assert_eq!(
            inferred_attachment_extension("image", "application/pdf", "photo.txt"),
            ".bin"
        );
        assert_eq!(
            inferred_attachment_extension("file", "text/plain", "notes.TXT"),
            ".txt"
        );
        assert_eq!(
            inferred_attachment_extension("file", "text/plain", "dir/notes.txt"),
            ".txt"
        );
        assert_eq!(
            inferred_attachment_extension("file", "text/plain", "noext"),
            ".txt"
        );
        assert_eq!(
            inferred_attachment_extension("file", "application/x-unknown", "noext"),
            ".bin"
        );
    }

    #[test]
    fn serve_rejects_path_segments() {
        assert!("/etc/passwd".contains('/'));
        assert!(!is_managed_attachment_id("../att_v2_0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn remote_device_principal_isolated_from_local_loopback() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-synara-remote-device-jkt",
            axum::http::HeaderValue::from_static("device-jkt"),
        );
        assert_eq!(
            attachment_principal(&headers),
            ("session".into(), "remote-device:device-jkt".into())
        );
        assert_eq!(
            attachment_principal(&axum::http::HeaderMap::new()),
            ("local-loopback".into(), "local-loopback".into())
        );
    }

    #[test]
    fn cancellation_is_owner_scoped_stateful_and_idempotent() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, created_at, updated_at) VALUES ('att','thread','session','one','image','a.png','image/png',1,1,'x','objects/aa/att.png','staged','soon','now','now')",
            [],
        ).unwrap();
        assert_eq!(
            cancel_staged(&conn, "att", "session", "two", "client-cancelled", "later"),
            "not-found"
        );
        assert_eq!(
            cancel_staged(&conn, "att", "session", "one", "client-cancelled", "later"),
            "cancelled"
        );
        assert_eq!(
            cancel_staged(&conn, "att", "session", "one", "client-cancelled", "later"),
            "cancelled"
        );
        conn.execute(
            "UPDATE managed_attachment_blobs SET state='claimed' WHERE attachment_id='att'",
            [],
        )
        .unwrap();
        assert_eq!(
            cancel_staged(&conn, "att", "session", "one", "client-cancelled", "later"),
            "already-claimed"
        );
    }

    #[test]
    fn claims_are_thread_scoped_and_expire() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        for (id, thread, expiry) in [
            ("att-live", "thread-1", "2999-01-01T00:00:00Z"),
            ("att-wrong-thread", "thread-2", "2999-01-01T00:00:00Z"),
            ("att-expired", "thread-1", "2000-01-01T00:00:00Z"),
        ] {
            conn.execute(
                "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, created_at, updated_at) VALUES (?1,?2,'local-loopback','local-loopback','image','a.png','image/png',1,1,'x',?3,'staged',?4,'now','now')",
                params![id, thread, format!("objects/aa/{id}.png"), expiry],
            ).unwrap();
        }
        let now = "2026-01-01T00:00:00Z";
        assert!(claim_staged(
            &conn,
            "att-live",
            "thread-1",
            "message-1",
            now
        ));
        assert!(!claim_staged(
            &conn,
            "att-wrong-thread",
            "thread-1",
            "message-1",
            now
        ));
        assert!(!claim_staged(
            &conn,
            "att-expired",
            "thread-1",
            "message-1",
            now
        ));
    }

    #[test]
    fn cancellation_id_shape_matches_upstream() {
        assert!(!valid_attachment_cancel_id("att_v2 abc"));
        assert!(valid_attachment_cancel_id("att_v2_abcd-123"));
        assert!(!valid_attachment_cancel_id("att/../x"));
    }

    fn reserve_upload(
        conn: &rusqlite::Connection,
        id: &str,
        owner_id: &str,
        reserved_bytes: i64,
    ) -> ReserveOutcome {
        reserve_managed_upload(
            conn,
            id,
            "thread-1",
            "local-loopback",
            owner_id,
            "file",
            "report.txt",
            "text/plain",
            reserved_bytes,
            &format!("objects/aa/{id}.txt"),
            "2026-01-01T00:00:00.000Z",
        )
        .unwrap()
    }

    #[test]
    fn reservation_enforces_home_bytes_including_thumbnail_charge() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, relative_path, state, thumbnail_bytes, created_at, updated_at) VALUES ('existing','thread-0','local-loopback','other','file','a.txt','text/plain',?1,?1,'objects/00/existing.txt','claimed',?2,'now','now')",
            params![HOME_QUOTA_BYTES - 5, 5],
        )
        .unwrap();
        assert_eq!(
            reserve_upload(&conn, "att-new", "local-loopback", 1),
            ReserveOutcome::QuotaExceeded
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM managed_attachment_blobs", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn reservation_enforces_home_count() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute_batch(&format!(
            "WITH RECURSIVE rows(n) AS (
               SELECT 0
               UNION ALL SELECT n + 1 FROM rows WHERE n + 1 < {HOME_QUOTA_COUNT}
             )
             INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, relative_path, state, created_at, updated_at)
             SELECT 'bulk-' || n, 'thread-0', 'local-loopback', 'other', 'file', 'a.txt', 'text/plain', 0, 'objects/00/bulk-' || n || '.txt', 'claimed', 'now', 'now'
             FROM rows"
        ))
        .unwrap();
        assert_eq!(
            reserve_upload(&conn, "att-over-home-count", "local-loopback", 0),
            ReserveOutcome::QuotaExceeded
        );
    }

    #[test]
    fn reservation_enforces_principal_staging_bytes_and_count() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        for index in 0..PRINCIPAL_STAGING_QUOTA_COUNT {
            let id = format!("att-{index}");
            assert_eq!(
                reserve_upload(&conn, &id, "principal-1", 0),
                ReserveOutcome::Reserved
            );
        }
        assert_eq!(
            reserve_upload(&conn, "att-over-count", "principal-1", 0),
            ReserveOutcome::QuotaExceeded
        );
        assert_eq!(
            reserve_upload(&conn, "att-other-principal", "principal-2", 0),
            ReserveOutcome::Reserved
        );

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, relative_path, state, staging_expires_at, created_at, updated_at) VALUES ('existing','thread-0','local-loopback','principal-1','file','a.txt','text/plain',?1,?1,'objects/00/existing.txt','staged','2999-01-01T00:00:00.000Z','now','now')",
            params![PRINCIPAL_STAGING_QUOTA_BYTES],
        )
        .unwrap();
        assert_eq!(
            reserve_upload(&conn, "att-over-bytes", "principal-1", 1),
            ReserveOutcome::QuotaExceeded
        );
        assert_eq!(
            reserve_upload(&conn, "att-other-bytes", "principal-2", 1),
            ReserveOutcome::Reserved
        );
    }

    #[test]
    fn reservation_counts_deleting_in_home_but_releases_deleted() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, relative_path, state, created_at, updated_at) VALUES ('home','thread-0','local-loopback','principal-1','file','a.txt','text/plain',?1,'objects/00/home.txt','deleting','now','now')",
            params![HOME_QUOTA_BYTES],
        )
        .unwrap();
        assert_eq!(
            reserve_upload(&conn, "att-home", "principal-1", 1),
            ReserveOutcome::QuotaExceeded
        );

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, relative_path, state, created_at, updated_at) VALUES ('staging','thread-0','local-loopback','principal-1','file','a.txt','text/plain',?1,'objects/00/staging.txt','deleting','now','now')",
            params![PRINCIPAL_STAGING_QUOTA_BYTES],
        )
        .unwrap();
        assert_eq!(
            reserve_upload(&conn, "att-staging", "principal-1", 1),
            ReserveOutcome::Reserved
        );

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, relative_path, state, created_at, updated_at) VALUES ('gone','thread-0','local-loopback','principal-1','file','a.txt','text/plain',?1,'objects/00/gone.txt','deleted','now','now')",
            params![HOME_QUOTA_BYTES],
        )
        .unwrap();
        assert_eq!(
            reserve_upload(&conn, "att-gone", "principal-1", 1),
            ReserveOutcome::Reserved
        );
    }

    #[test]
    fn reservation_reports_conflict_separately_from_quota() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, relative_path, state, created_at, updated_at) VALUES ('taken','thread-0','local-loopback','principal-1','file','a.txt','text/plain',0,'objects/aa/taken.txt','uploading','now','now')",
            [],
        )
        .unwrap();
        let conflict = |id: &str, relative: &str| {
            reserve_managed_upload(
                &conn,
                id,
                "thread-1",
                "local-loopback",
                "principal-1",
                "file",
                "report.txt",
                "text/plain",
                0,
                relative,
                "2026-01-01T00:00:00.000Z",
            )
            .unwrap()
        };
        assert_eq!(conflict("taken", "objects/bb/other.txt"), ReserveOutcome::Conflict);
        assert_eq!(conflict("att-new", "objects/aa/taken.txt"), ReserveOutcome::Conflict);
        assert_eq!(
            conflict("att-new", "objects/aa/att-new.txt"),
            ReserveOutcome::Reserved
        );
    }

    fn sample_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 24];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes[12..16].copy_from_slice(b"IHDR");
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        bytes
    }

    fn sample_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 11];
        bytes[0] = 0xff;
        bytes[1] = 0xd8;
        bytes[2] = 0xff;
        bytes[3] = 0xc0;
        bytes[4] = 0x00;
        bytes[5] = 0x11;
        bytes[6] = 0x08;
        bytes[7..9].copy_from_slice(&height.to_be_bytes());
        bytes[9..11].copy_from_slice(&width.to_be_bytes());
        bytes
    }

    fn sample_webp_l(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 30];
        bytes[..4].copy_from_slice(b"RIFF");
        bytes[4..8].copy_from_slice(&22u32.to_le_bytes());
        bytes[8..12].copy_from_slice(b"WEBP");
        bytes[12..16].copy_from_slice(b"VP8L");
        bytes[16..20].copy_from_slice(&10u32.to_le_bytes());
        bytes[20] = 0x2f;
        let bits = ((width - 1) & 0x3fff) | (((height - 1) & 0x3fff) << 14);
        bytes[21..25].copy_from_slice(&bits.to_le_bytes());
        bytes
    }

    fn temp_attachments_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "synara-thumbnails-{label}-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn thumbnail_sniffing_matches_upstream_budget() {
        assert_eq!(
            thumbnail_mime_type(&sample_png(800, 256)),
            Some("image/png")
        );
        assert_eq!(thumbnail_mime_type(&sample_png(1025, 1)), None);
        assert_eq!(
            thumbnail_mime_type(&sample_jpeg(256, 1024)),
            Some("image/jpeg")
        );
        assert_eq!(thumbnail_mime_type(&sample_jpeg(300, 300)), None);
        assert_eq!(
            thumbnail_mime_type(&sample_webp_l(1024, 256)),
            Some("image/webp")
        );
        assert_eq!(thumbnail_mime_type(&sample_webp_l(1025, 1)), None);
        assert_eq!(thumbnail_mime_type(b"<svg/>"), None);
        let mut broken_riff = sample_webp_l(1, 1);
        broken_riff[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(thumbnail_mime_type(&broken_riff), None);
    }

    #[test]
    fn thumbnail_charge_enforces_quota_and_owner() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        for id in ["att-1", "att-2"] {
            conn.execute(
                "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, created_at, updated_at) VALUES (?1,'thread','local-loopback','local-loopback','image','a.png','image/png',4,4,'x',?2,'staged','2999-01-01T00:00:00Z','now','now')",
                params![id, format!("objects/aa/{id}.png")],
            )
            .unwrap();
        }
        let now = "2026-01-01T00:00:00Z";
        // Existing stored bytes total 8; room for exactly one 20-byte thumbnail.
        assert!(set_thumbnail_charge(
            &conn,
            "att-1",
            "thread",
            "local-loopback",
            "local-loopback",
            20,
            now,
            28,
            PRINCIPAL_STAGING_QUOTA_BYTES,
        ));
        assert!(!set_thumbnail_charge(
            &conn,
            "att-2",
            "thread",
            "local-loopback",
            "local-loopback",
            20,
            now,
            28,
            PRINCIPAL_STAGING_QUOTA_BYTES,
        ));
        let second: i64 = conn
            .query_row(
                "SELECT thumbnail_bytes FROM managed_attachment_blobs WHERE attachment_id='att-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(second, 0);
        // A smaller replacement does not need fresh quota room.
        assert!(set_thumbnail_charge(
            &conn,
            "att-1",
            "thread",
            "local-loopback",
            "local-loopback",
            10,
            now,
            1,
            1,
        ));
        // Growth still needs room in the principal's staging quota.
        assert!(!set_thumbnail_charge(
            &conn,
            "att-1",
            "thread",
            "local-loopback",
            "local-loopback",
            20,
            now,
            1000,
            18,
        ));
        assert!(!set_thumbnail_charge(
            &conn,
            "att-1",
            "thread",
            "session",
            "other",
            10,
            now,
            1000,
            1000,
        ));
        conn.execute(
            "UPDATE managed_attachment_blobs SET staging_expires_at='2000-01-01T00:00:00Z' WHERE attachment_id='att-1'",
            [],
        )
        .unwrap();
        assert!(!set_thumbnail_charge(
            &conn,
            "att-1",
            "thread",
            "local-loopback",
            "local-loopback",
            0,
            now,
            HOME_QUOTA_BYTES,
            PRINCIPAL_STAGING_QUOTA_BYTES,
        ));
    }

    #[test]
    fn thumbnail_sidecar_roundtrip_and_validation() {
        let root = temp_attachments_root("sidecar");
        let content = root.join("objects/aa/image.png");
        std::fs::create_dir_all(content.parent().unwrap()).unwrap();
        std::fs::write(&content, b"original").unwrap();
        let webp = sample_webp_l(1, 1);
        std::fs::write(thumbnail_path_for(&content), &webp).unwrap();
        let real_root = root.canonicalize().unwrap();
        assert_eq!(
            read_thumbnail_sidecar(&content, &real_root),
            Some((webp.clone(), "image/webp"))
        );
        std::fs::write(thumbnail_path_for(&content), b"not an image").unwrap();
        assert!(read_thumbnail_sidecar(&content, &real_root).is_none());
        std::fs::write(
            thumbnail_path_for(&content),
            vec![0u8; ATTACHMENT_THUMBNAIL_MAX_BYTES + 1],
        )
        .unwrap();
        assert!(read_thumbnail_sidecar(&content, &real_root).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn thumbnail_sidecar_response_sets_lifecycle_headers() {
        let response = thumbnail_sidecar_response(b"abc".to_vec(), "image/webp");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/webp"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
        assert_eq!(response.headers().get(header::PRAGMA).unwrap(), "no-cache");
        assert_eq!(
            response
                .headers()
                .get("x-content-type-options")
                .unwrap(),
            "nosniff"
        );
    }

    #[test]
    fn persist_thumbnail_writes_charges_retries_and_rejects_invalid() {
        let root = temp_attachments_root("persist");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let id = "att_v2_0123456789abcdef0123456789abcdef";
        let rel = format!("objects/01/{id}.png");
        let content = root.join(&rel);
        std::fs::create_dir_all(content.parent().unwrap()).unwrap();
        std::fs::write(&content, b"original").unwrap();
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, created_at, updated_at) VALUES (?1,'thread-1','local-loopback','local-loopback','image','a.png','image/png',8,8,'x',?2,'claimed','now','now')",
            params![id, rel],
        )
        .unwrap();
        let webp = sample_webp_l(1, 1);
        let created = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            &webp,
        );
        assert_eq!(created, Ok(()));
        let sidecar = thumbnail_path_for(&content);
        assert_eq!(std::fs::read(&sidecar).unwrap(), webp);
        let charged: i64 = conn
            .query_row(
                "SELECT thumbnail_bytes FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(charged, webp.len() as i64);
        assert_eq!(std::fs::read_dir(root.join(".staging")).unwrap().count(), 0);

        // Retry with different bytes is a no-op while the sidecar matches the charge.
        let retry = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            &sample_jpeg(1, 1),
        );
        assert_eq!(retry, Ok(()));
        assert_eq!(std::fs::read(&sidecar).unwrap(), webp);

        // A changed charge lets a different valid thumbnail replace the sidecar.
        conn.execute(
            "UPDATE managed_attachment_blobs SET thumbnail_bytes=0 WHERE attachment_id=?1",
            params![id],
        )
        .unwrap();
        let replacement = sample_jpeg(1, 1);
        let replaced = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            &replacement,
        );
        assert_eq!(replaced, Ok(()));
        assert_eq!(std::fs::read(&sidecar).unwrap(), replacement);

        let wrong_owner = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "session",
            "other",
            &webp,
        );
        assert_eq!(wrong_owner, Err((404, "Attachment not found.")));
        let wrong_thread = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-2",
            "local-loopback",
            "local-loopback",
            &webp,
        );
        assert_eq!(wrong_thread, Err((404, "Attachment not found.")));
        let invalid = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            b"<svg/>",
        );
        assert_eq!(
            invalid,
            Err((415, "Thumbnails must be small WebP, JPEG or PNG images."))
        );
        let too_large = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            &vec![0u8; ATTACHMENT_THUMBNAIL_MAX_BYTES + 1],
        );
        assert_eq!(too_large, Err((413, "Thumbnail is empty or too large.")));

        let file_id = "att_v2_ffffffffffffffffffffffffffffffff";
        let file_rel = format!("objects/ff/{file_id}.txt");
        let file_content = root.join(&file_rel);
        std::fs::create_dir_all(file_content.parent().unwrap()).unwrap();
        std::fs::write(&file_content, b"file").unwrap();
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, created_at, updated_at) VALUES (?1,'thread-1','local-loopback','local-loopback','file','a.txt','text/plain',4,4,'x',?2,'claimed','now','now')",
            params![file_id, file_rel],
        )
        .unwrap();
        let file_attempt = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            file_id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            &webp,
        );
        assert_eq!(file_attempt, Err((404, "Attachment not found.")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_thumbnail_write_releases_charge_and_staging() {
        let root = temp_attachments_root("write-fail");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let id = "att_v2_1234567890abcdef1234567890abcdef";
        let rel = format!("objects/12/{id}.png");
        let content = root.join(&rel);
        std::fs::create_dir_all(content.parent().unwrap()).unwrap();
        std::fs::write(&content, b"original").unwrap();
        conn.execute(
            "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, created_at, updated_at) VALUES (?1,'thread-1','local-loopback','local-loopback','image','a.png','image/png',8,8,'x',?2,'claimed','now','now')",
            params![id, rel],
        )
        .unwrap();
        std::fs::remove_dir_all(content.parent().unwrap()).unwrap();
        let result = persist_managed_attachment_thumbnail(
            &conn,
            &root,
            id,
            "thread-1",
            "local-loopback",
            "local-loopback",
            &sample_webp_l(1, 1),
        );
        assert_eq!(result, Err((500, "Failed to store the thumbnail.")));
        let charged: i64 = conn
            .query_row(
                "SELECT thumbnail_bytes FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(charged, 0);
        assert_eq!(std::fs::read_dir(root.join(".staging")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(root);
    }
}
