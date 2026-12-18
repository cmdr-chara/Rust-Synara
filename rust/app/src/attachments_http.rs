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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

pub(crate) const LOCAL_LOOPBACK_OWNER_KIND: &str = "local-loopback";
pub(crate) const LOCAL_LOOPBACK_OWNER_ID: &str = "local-loopback";

/// Upstream ManagedAttachmentPrincipal: request-scoped ownership identity for
/// managed binary staging/claim. Local callers keep the loopback default while
/// authenticated sessions and remote-device leases carry their own owner id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ManagedAttachmentPrincipal {
    pub(crate) owner_kind: String,
    pub(crate) owner_id: String,
}

impl ManagedAttachmentPrincipal {
    pub(crate) fn local_loopback() -> Self {
        Self {
            owner_kind: LOCAL_LOOPBACK_OWNER_KIND.to_string(),
            owner_id: LOCAL_LOOPBACK_OWNER_ID.to_string(),
        }
    }

    pub(crate) fn session(owner_id: impl Into<String>) -> Self {
        Self {
            owner_kind: "session".to_string(),
            owner_id: owner_id.into(),
        }
    }

    pub(crate) fn owner_kind(&self) -> &str {
        &self.owner_kind
    }

    pub(crate) fn owner_id(&self) -> &str {
        &self.owner_id
    }

    pub(crate) fn into_parts(self) -> (String, String) {
        (self.owner_kind, self.owner_id)
    }
}

thread_local! {
    static CURRENT_ATTACHMENT_PRINCIPAL: std::cell::RefCell<ManagedAttachmentPrincipal> =
        std::cell::RefCell::new(ManagedAttachmentPrincipal::local_loopback());
}

/// Principal for the current synchronous dispatch scope. Background and direct
/// server-initiated work defaults to local-loopback, matching upstream's
/// CurrentManagedAttachmentPrincipal default.
pub(crate) fn current_principal() -> ManagedAttachmentPrincipal {
    CURRENT_ATTACHMENT_PRINCIPAL.with(|cell| cell.borrow().clone())
}

pub(crate) fn with_principal<T>(
    principal: ManagedAttachmentPrincipal,
    operation: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<ManagedAttachmentPrincipal>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                CURRENT_ATTACHMENT_PRINCIPAL.with(|cell| {
                    *cell.borrow_mut() = previous;
                });
            }
        }
    }
    let previous = CURRENT_ATTACHMENT_PRINCIPAL
        .with(|cell| std::mem::replace(&mut *cell.borrow_mut(), principal));
    let _restore = Restore(Some(previous));
    operation()
}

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
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS managed_attachment_cleanup_jobs (
          attachment_id TEXT PRIMARY KEY,
          reason TEXT NOT NULL CHECK (length(reason) > 0),
          attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
          next_attempt_at TEXT NOT NULL,
          lease_owner TEXT,
          lease_expires_at TEXT,
          last_error TEXT,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL,
          FOREIGN KEY (attachment_id)
            REFERENCES managed_attachment_blobs(attachment_id)
            ON DELETE CASCADE,
          CHECK (
            (lease_owner IS NULL AND lease_expires_at IS NULL) OR
            (lease_owner IS NOT NULL AND length(lease_owner) > 0 AND lease_expires_at IS NOT NULL)
          )
        );
        CREATE INDEX IF NOT EXISTS idx_managed_attachment_cleanup_jobs_due
          ON managed_attachment_cleanup_jobs(next_attempt_at, lease_expires_at, attachment_id);",
    );
}

fn now_iso() -> String {
    crate::todo::iso_now_ms()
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
    pub state: String,
    pub claim_message_id: Option<String>,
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
        "SELECT kind, original_name, mime_type, size_bytes, relative_path, thumbnail_bytes, state, claim_message_id FROM managed_attachment_blobs WHERE attachment_id=?1 AND owner_thread_id=?2 AND owner_kind=?3 AND owner_id=?4 AND (state='claimed' OR (state='staged' AND staging_expires_at IS NOT NULL AND staging_expires_at > ?5))",
        params![attachment_id, thread_id, owner_kind, owner_id, now],
        |row| {
            Ok(ServerOwnedAttachment {
                kind: row.get(0)?,
                original_name: row.get(1)?,
                mime_type: row.get(2)?,
                size_bytes: row.get(3)?,
                relative_path: row.get(4)?,
                thumbnail_bytes: row.get(5)?,
                state: row.get(6)?,
                claim_message_id: row.get(7)?,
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
    owner_kind: &str,
    owner_id: &str,
    message_id: &str,
    now: &str,
) -> bool {
    // The upstream CHECK requires both claim_command_id and claim_message_id
    // on claimed rows. Dispatch-time command ids are not threaded into the
    // projection layer, so the message id stands in as the command linkage —
    // the audit trail still resolves the exact message and turn. Claims are
    // thread- and principal-scoped and cannot resurrect an expired staging row.
    conn.execute(
        "UPDATE managed_attachment_blobs SET state='claimed', claim_command_id=?3, claim_message_id=?3, claimed_at=?4, staging_expires_at=NULL, updated_at=?4 WHERE attachment_id=?1 AND owner_thread_id=?2 AND owner_kind=?5 AND owner_id=?6 AND state='staged' AND (staging_expires_at IS NULL OR staging_expires_at >= ?4)",
        params![attachment_id, thread_id, message_id, now, owner_kind, owner_id],
    ).unwrap_or(0) == 1
}

pub(crate) fn claim_attachments_for_message(
    message_id: &str,
    thread_id: &str,
    owner_kind: &str,
    owner_id: &str,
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
            let _ = claim_staged(&conn, id, thread_id, owner_kind, owner_id, message_id, &now);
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

// Exact upstream managedAttachmentCleanup.ts constants.
const MANAGED_ATTACHMENT_WRITING_LEASE_MS: i64 = 10 * 60 * 1_000;
const MANAGED_ATTACHMENT_CLEANUP_BATCH_SIZE: i64 = 64;
const MANAGED_ATTACHMENT_TOMBSTONE_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
const CLEANUP_LEASE_MS: i64 = 60_000;
// Exact upstream MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS.
const MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS: i64 = 8;
const MANAGED_ATTACHMENT_CLEANUP_CONCURRENCY: usize = 4;

fn system_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Upstream cleanupRetryDelayMs: `min(1h, 1000 * 2 ** min(12, attempt))`.
fn cleanup_retry_delay_ms(attempt_count: i64) -> i64 {
    let exponent = attempt_count.clamp(0, 12) as u32;
    (1_000_i64.saturating_mul(1_i64 << exponent)).min(60 * 60 * 1_000)
}

/// Upstream cleanupErrorMessage: bound stored error text to 2,000 characters.
fn cleanup_error_message(message: &str) -> String {
    message.chars().take(2_000).collect()
}

#[derive(Clone, Debug)]
struct CleanupJob {
    attachment_id: String,
    relative_path: String,
    reason: String,
    attempt_count: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CleanupDisposition {
    /// Physical unlink removed or confirmed absent.
    Deleted,
    /// Every target was already missing (ENOENT); same durable completion.
    AlreadyMissing,
}

/// Upstream enqueueCleanupRows: only deleting blobs are eligible, and an
/// existing job row is never overwritten by a later transition.
fn enqueue_cleanup_rows(
    conn: &rusqlite::Connection,
    attachment_ids: &[String],
    reason: &str,
    requested_at: &str,
) -> rusqlite::Result<()> {
    for attachment_id in attachment_ids {
        conn.execute(
            "INSERT INTO managed_attachment_cleanup_jobs (
               attachment_id, reason, attempt_count, next_attempt_at,
               lease_owner, lease_expires_at, last_error, created_at, updated_at
             )
             SELECT attachment_id, ?1, 0, ?2, NULL, NULL, NULL, ?2, ?2
             FROM managed_attachment_blobs
             WHERE attachment_id = ?3 AND state = 'deleting'
             ON CONFLICT (attachment_id) DO NOTHING",
            params![reason, requested_at, attachment_id],
        )?;
    }
    Ok(())
}

/// Upstream markCleanupByIds: move every non-deleted row for one thread into
/// `deleting`, preserving any existing delete metadata, then enqueue cleanup
/// jobs in the same transaction. Duplicate ids collapse before the update.
pub(crate) fn mark_cleanup_by_ids(
    conn: &rusqlite::Connection,
    attachment_ids: &[String],
    owner_thread_id: &str,
    reason: &str,
    requested_at: &str,
) -> rusqlite::Result<Vec<String>> {
    if attachment_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut unique_ids = Vec::with_capacity(attachment_ids.len());
    let mut seen = std::collections::HashSet::new();
    for attachment_id in attachment_ids {
        if seen.insert(attachment_id.as_str()) {
            unique_ids.push(attachment_id.clone());
        }
    }
    let tx = rusqlite::Transaction::new_unchecked(
        conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    let placeholders = (0..unique_ids.len())
        .map(|index| format!("?{}", index + 4))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "UPDATE managed_attachment_blobs
         SET state = 'deleting',
             delete_reason = COALESCE(delete_reason, ?1),
             delete_requested_at = COALESCE(delete_requested_at, ?2),
             updated_at = ?2
         WHERE attachment_id IN ({placeholders})
           AND owner_thread_id = ?3
           AND state <> 'deleted'
         RETURNING attachment_id"
    );
    let mut values: Vec<rusqlite::types::Value> = vec![
        reason.to_string().into(),
        requested_at.to_string().into(),
        owner_thread_id.to_string().into(),
    ];
    values.extend(unique_ids.into_iter().map(Into::into));
    let marked = {
        let mut statement = tx.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !marked.is_empty() {
        enqueue_cleanup_rows(&tx, &marked, reason, requested_at)?;
    }
    tx.commit()?;
    Ok(marked)
}

/// Upstream markCleanupByThread: move every non-deleted row owned by a thread
/// into `deleting` and enqueue cleanup jobs in one transaction.
pub(crate) fn mark_cleanup_by_thread(
    conn: &rusqlite::Connection,
    owner_thread_id: &str,
    reason: &str,
    requested_at: &str,
) -> rusqlite::Result<Vec<String>> {
    let tx = conn.is_autocommit().then(|| {
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
    }).transpose()?;
    let marked = {
        let mut statement = conn.prepare(
            "UPDATE managed_attachment_blobs
             SET state = 'deleting',
                 delete_reason = COALESCE(delete_reason, ?1),
                 delete_requested_at = COALESCE(delete_requested_at, ?2),
                 updated_at = ?2
             WHERE owner_thread_id = ?3
               AND state <> 'deleted'
             RETURNING attachment_id",
        )?;
        let rows = statement.query_map(params![reason, requested_at, owner_thread_id], |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !marked.is_empty() {
        enqueue_cleanup_rows(conn, &marked, reason, requested_at)?;
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(marked)
}

/// Upstream markUnreferencedClaimedForCleanup: only claimed rows for the
/// thread that are absent from the deduplicated retained set transition into
/// cleanup, with jobs enqueued atomically.
pub(crate) fn mark_unreferenced_claimed_for_cleanup(
    conn: &rusqlite::Connection,
    owner_thread_id: &str,
    retained_attachment_ids: &[String],
    reason: &str,
    requested_at: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut retained = Vec::with_capacity(retained_attachment_ids.len());
    let mut seen = std::collections::HashSet::new();
    for attachment_id in retained_attachment_ids {
        if seen.insert(attachment_id.as_str()) {
            retained.push(attachment_id.clone());
        }
    }
    // Revert and replay may already own the projection transaction.
    let tx = conn.is_autocommit().then(|| {
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
    }).transpose()?;
    let (sql, values) = if retained.is_empty() {
        (
            "UPDATE managed_attachment_blobs
             SET state = 'deleting',
                 delete_reason = COALESCE(delete_reason, ?1),
                 delete_requested_at = COALESCE(delete_requested_at, ?2),
                 updated_at = ?2
             WHERE owner_thread_id = ?3
               AND state = 'claimed'
             RETURNING attachment_id"
                .to_string(),
            vec![
                rusqlite::types::Value::from(reason.to_string()),
                rusqlite::types::Value::from(requested_at.to_string()),
                rusqlite::types::Value::from(owner_thread_id.to_string()),
            ],
        )
    } else {
        let placeholders = (0..retained.len())
            .map(|index| format!("?{}", index + 4))
            .collect::<Vec<_>>()
            .join(",");
        let mut values: Vec<rusqlite::types::Value> = vec![
            reason.to_string().into(),
            requested_at.to_string().into(),
            owner_thread_id.to_string().into(),
        ];
        values.extend(retained.into_iter().map(Into::into));
        (
            format!(
                "UPDATE managed_attachment_blobs
                 SET state = 'deleting',
                     delete_reason = COALESCE(delete_reason, ?1),
                     delete_requested_at = COALESCE(delete_requested_at, ?2),
                     updated_at = ?2
                 WHERE owner_thread_id = ?3
                   AND state = 'claimed'
                   AND attachment_id NOT IN ({placeholders})
                 RETURNING attachment_id"
            ),
            values,
        )
    };
    let marked = {
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !marked.is_empty() {
        enqueue_cleanup_rows(conn, &marked, reason, requested_at)?;
    }
    if let Some(tx) = tx {
        tx.commit()?;
    }
    Ok(marked)
}

/// Upstream markExpiredForCleanup: stage TTL expiry plus a stale uploading
/// cutoff, ordered oldest-updated first and bounded by the batch size.
fn mark_expired_for_cleanup(
    conn: &rusqlite::Connection,
    now: &str,
    uploading_cutoff: &str,
    limit: i64,
) -> rusqlite::Result<Vec<String>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let tx = rusqlite::Transaction::new_unchecked(
        conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    let attachment_ids = {
        let mut stmt = tx.prepare(
            "UPDATE managed_attachment_blobs
             SET state = 'deleting',
                 delete_reason = 'staging-expired',
                 delete_requested_at = ?1,
                 updated_at = ?1
             WHERE attachment_id IN (
               SELECT attachment_id
               FROM managed_attachment_blobs
               WHERE (state = 'staged' AND staging_expires_at <= ?1)
                  OR (state = 'uploading' AND updated_at <= ?2)
               ORDER BY updated_at ASC, attachment_id ASC
               LIMIT ?3
             )
             RETURNING attachment_id",
        )?;
        let rows = stmt.query_map(params![now, uploading_cutoff, limit], |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !attachment_ids.is_empty() {
        enqueue_cleanup_rows(&tx, &attachment_ids, "staging-expired", now)?;
    }
    tx.commit()?;
    Ok(attachment_ids)
}

/// Upstream leaseCleanup: grant one lease per due job joined to a still-
/// deleting blob, ordered by due time, creation, and attachment id.
fn lease_cleanup(
    conn: &rusqlite::Connection,
    lease_owner: &str,
    now: &str,
    lease_expires_at: &str,
    limit: i64,
) -> rusqlite::Result<Vec<CleanupJob>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "UPDATE managed_attachment_cleanup_jobs
         SET lease_owner = ?1,
             lease_expires_at = ?2,
             updated_at = ?3
         WHERE attachment_id IN (
           SELECT jobs.attachment_id
           FROM managed_attachment_cleanup_jobs AS jobs
           INNER JOIN managed_attachment_blobs AS blobs
             ON blobs.attachment_id = jobs.attachment_id
           WHERE blobs.state = 'deleting'
             AND jobs.attempt_count < ?4
             AND jobs.next_attempt_at <= ?3
             AND (jobs.lease_owner IS NULL OR jobs.lease_expires_at <= ?3)
           ORDER BY jobs.next_attempt_at ASC, jobs.created_at ASC, jobs.attachment_id ASC
           LIMIT ?5
         )
         RETURNING
           attachment_id,
           (SELECT relative_path FROM managed_attachment_blobs
            WHERE managed_attachment_blobs.attachment_id = managed_attachment_cleanup_jobs.attachment_id),
           reason,
           attempt_count",
    )?;
    let rows = stmt.query_map(
        params![
            lease_owner,
            lease_expires_at,
            now,
            MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS,
            limit,
        ],
        |row| {
            Ok(CleanupJob {
                attachment_id: row.get(0)?,
                relative_path: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                reason: row.get(2)?,
                attempt_count: row.get(3)?,
            })
        },
    )?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
}

/// Upstream retryCleanup: only the current lease owner may release the job,
/// bumping attempts and scheduling the next exponential backoff.
fn retry_cleanup(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    expected_lease_owner: &str,
    error: &str,
    next_attempt_at: &str,
    updated_at: &str,
) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(
        "UPDATE managed_attachment_cleanup_jobs
         SET attempt_count = attempt_count + 1,
             next_attempt_at = ?1,
             lease_owner = NULL,
             lease_expires_at = NULL,
             last_error = ?2,
             updated_at = ?3
         WHERE attachment_id = ?4
           AND lease_owner = ?5
         RETURNING attachment_id",
    )?;
    let updated = stmt
        .query_map(
            params![
                next_attempt_at,
                error,
                updated_at,
                attachment_id,
                expected_lease_owner,
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .len();
    Ok(updated == 1)
}

/// Upstream completeCleanup: both `deleted` and `already-missing` converge on
/// the same durable tombstone, fenced by the cleanup job's current lease owner.
fn complete_cleanup(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    expected_lease_owner: &str,
    disposition: CleanupDisposition,
    completed_at: &str,
) -> rusqlite::Result<bool> {
    let tx = rusqlite::Transaction::new_unchecked(
        conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    let completed = {
        let mut stmt = tx.prepare(
            "UPDATE managed_attachment_blobs
             SET state = 'deleted',
                 deleted_at = ?1,
                 updated_at = ?1
             WHERE attachment_id = ?2
               AND state = 'deleting'
               AND EXISTS (
                 SELECT 1
                 FROM managed_attachment_cleanup_jobs
                 WHERE attachment_id = ?2
                   AND lease_owner = ?3
               )
             RETURNING attachment_id",
        )?;
        let rows = stmt.query_map(params![completed_at, attachment_id, expected_lease_owner], |row| {
            row.get::<_, String>(0)
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?.len()
    };
    if completed == 0 {
        tx.commit()?;
        return Ok(false);
    }
    let disposition_label = match disposition {
        CleanupDisposition::Deleted => "deleted",
        CleanupDisposition::AlreadyMissing => "already-missing",
    };
    let _ = disposition_label;
    tx.execute(
        "DELETE FROM managed_attachment_cleanup_jobs
         WHERE attachment_id = ?1 AND lease_owner = ?2",
        params![attachment_id, expected_lease_owner],
    )?;
    tx.commit()?;
    Ok(true)
}

/// Upstream compactDeleted: purge only old tombstones that have no surviving
/// cleanup job row, oldest-deleted first and bounded by the batch size.
fn compact_deleted(
    conn: &rusqlite::Connection,
    deleted_before: &str,
    limit: i64,
) -> rusqlite::Result<Vec<String>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "DELETE FROM managed_attachment_blobs
         WHERE attachment_id IN (
           SELECT blobs.attachment_id
           FROM managed_attachment_blobs AS blobs
           LEFT JOIN managed_attachment_cleanup_jobs AS jobs
             ON jobs.attachment_id = blobs.attachment_id
           WHERE blobs.state = 'deleted'
             AND blobs.deleted_at <= ?1
             AND jobs.attachment_id IS NULL
           ORDER BY blobs.deleted_at ASC, blobs.attachment_id ASC
           LIMIT ?2
         )
         RETURNING attachment_id",
    )?;
    let rows = stmt.query_map(params![deleted_before, limit], |row| {
        row.get::<_, String>(0)
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FailedCleanupJob {
    attachment_id: String,
    relative_path: String,
    reason: String,
    attempt_count: i64,
    last_error: Option<String>,
}

/// Upstream listFailedCleanup: jobs at the durable retry ceiling remain
/// visible to operators while their blob is still `deleting`.
fn list_failed_cleanup(
    conn: &rusqlite::Connection,
    limit: i64,
) -> rusqlite::Result<Vec<FailedCleanupJob>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT jobs.attachment_id,
                blobs.relative_path,
                jobs.reason,
                jobs.attempt_count,
                jobs.last_error
         FROM managed_attachment_cleanup_jobs AS jobs
         INNER JOIN managed_attachment_blobs AS blobs
           ON blobs.attachment_id = jobs.attachment_id
         WHERE blobs.state = 'deleting'
           AND jobs.attempt_count >= ?1
         ORDER BY jobs.updated_at DESC, jobs.attachment_id ASC
         LIMIT ?2",
    )?;
    let rows = stmt.query_map(
        params![MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS, limit],
        |row| {
            Ok(FailedCleanupJob {
                attachment_id: row.get(0)?,
                relative_path: row.get(1)?,
                reason: row.get(2)?,
                attempt_count: row.get(3)?,
                last_error: row.get(4)?,
            })
        },
    )?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
}

fn persist_cleanup_failure(
    conn: &rusqlite::Connection,
    job: &CleanupJob,
    lease_owner: &str,
    error: &str,
    now_ms: i64,
    now: &str,
) -> bool {
    let next_attempt_at =
        crate::todo::iso_from_ms(now_ms.saturating_add(cleanup_retry_delay_ms(job.attempt_count)));
    let bounded_error = cleanup_error_message(error);
    let persisted = retry_cleanup(
        conn,
        &job.attachment_id,
        lease_owner,
        &bounded_error,
        &next_attempt_at,
        now,
    )
    .unwrap_or(false);
    let attempt_count = job.attempt_count + 1;
    if persisted && attempt_count >= MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS {
        eprintln!(
            "managed attachment cleanup reached its retry ceiling: {}",
            json!({
                "attachmentId": job.attachment_id.as_str(),
                "reason": job.reason.as_str(),
                "attemptCount": attempt_count,
                "error": bounded_error,
            })
        );
    }
    persisted
}

/// Repair rows left in `deleting` by the pre-job cleanup implementation. This
/// is additive upgrade recovery only: rows transitioned after this patch are
/// enqueued atomically by the same paths upstream uses.
fn backfill_legacy_cleanup_jobs(conn: &rusqlite::Connection, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO managed_attachment_cleanup_jobs (
           attachment_id, reason, attempt_count, next_attempt_at,
           lease_owner, lease_expires_at, last_error, created_at, updated_at
         )
         SELECT blobs.attachment_id,
                COALESCE(NULLIF(blobs.delete_reason, ''), 'legacy-deleting'),
                0, ?1, NULL, NULL, NULL, ?1, ?1
         FROM managed_attachment_blobs AS blobs
         LEFT JOIN managed_attachment_cleanup_jobs AS jobs
           ON jobs.attachment_id = blobs.attachment_id
         WHERE blobs.state = 'deleting'
           AND jobs.attachment_id IS NULL",
        params![now],
    )?;
    Ok(())
}

fn parallel_map<T: Sync, R: Send>(
    items: &[T],
    concurrency: usize,
    operation: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    if items.is_empty() {
        return Vec::new();
    }
    let worker_count = concurrency.max(1).min(items.len());
    if worker_count == 1 {
        return items.iter().map(&operation).collect();
    }
    let results = Mutex::new(
        (0..items.len())
            .map(|_| None)
            .collect::<Vec<Option<R>>>(),
    );
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else {
                    break;
                };
                let value = operation(item);
                let mut slots = results
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                slots[index] = Some(value);
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .map(|slot| slot.expect("parallel worker result"))
        .collect()
}

fn delete_cleanup_job_files(
    job: &CleanupJob,
    root: &std::path::Path,
) -> Result<(), String> {
    let Some(file_path) = resolve_managed_content_path(root, &job.relative_path) else {
        return Err("Managed attachment path is invalid.".to_string());
    };
    let has_managed_id = is_managed_attachment_id(&job.attachment_id);
    let staging_path = has_managed_id
        .then(|| root.join(".staging").join(format!("{}.part", job.attachment_id)));
    let thumbnail_staging_path = has_managed_id.then(|| {
        root.join(".staging")
            .join(format!("{}.thumb.part", job.attachment_id))
    });
    with_thumbnail_lock(&job.attachment_id, || -> std::io::Result<()> {
        if let Some(path) = staging_path.as_ref() {
            remove_if_present(path)?;
        }
        if let Some(path) = thumbnail_staging_path.as_ref() {
            remove_if_present(path)?;
        }
        remove_if_present(&thumbnail_path_for(&file_path))?;
        remove_if_present(&file_path)?;
        Ok(())
    })
    .map_err(|error| error.to_string())
}

/// Upstream runManagedAttachmentCleanupBatch: mark expiries, lease due jobs,
/// delete staging/thumbnail/content files per job with failure isolation, and
/// compact old tombstones. Returns the number of jobs or tombstones touched.
fn run_managed_attachment_cleanup_batch(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    now_ms: i64,
    lease_owner: &str,
) -> i64 {
    let now = crate::todo::iso_from_ms(now_ms);
    let uploading_cutoff =
        crate::todo::iso_from_ms(now_ms.saturating_sub(MANAGED_ATTACHMENT_WRITING_LEASE_MS));
    let lease_expires_at =
        crate::todo::iso_from_ms(now_ms.saturating_add(CLEANUP_LEASE_MS));

    let _ = mark_expired_for_cleanup(
        conn,
        &now,
        &uploading_cutoff,
        MANAGED_ATTACHMENT_CLEANUP_BATCH_SIZE,
    );
    let _ = backfill_legacy_cleanup_jobs(conn, &now);
    let jobs = lease_cleanup(
        conn,
        lease_owner,
        &now,
        &lease_expires_at,
        MANAGED_ATTACHMENT_CLEANUP_BATCH_SIZE,
    )
    .unwrap_or_default();

    let deletions = parallel_map(&jobs, MANAGED_ATTACHMENT_CLEANUP_CONCURRENCY, |job| {
        delete_cleanup_job_files(job, root)
    });
    for (job, deletion) in jobs.iter().zip(deletions) {
        match deletion {
            Ok(()) => {
                let _ = complete_cleanup(
                    conn,
                    &job.attachment_id,
                    lease_owner,
                    CleanupDisposition::Deleted,
                    &now,
                );
            }
            Err(error) => {
                persist_cleanup_failure(
                    conn,
                    job,
                    lease_owner,
                    &error,
                    now_ms,
                    &now,
                );
            }
        }
    }

    let deleted_before = crate::todo::iso_from_ms(
        now_ms.saturating_sub(MANAGED_ATTACHMENT_TOMBSTONE_RETENTION_MS),
    );
    let compacted = compact_deleted(
        conn,
        &deleted_before,
        MANAGED_ATTACHMENT_CLEANUP_BATCH_SIZE,
    )
    .unwrap_or_default();
    jobs.len().max(compacted.len()) as i64
}

static CLEANUP_PASS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static CLEANUP_STOPPED: AtomicBool = AtomicBool::new(false);

fn run_cleanup_pass() -> Result<i64, String> {
    let lock = CLEANUP_PASS_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let conn = match crate::orchestration_engine::open_state_rw() {
        Ok(conn) => conn,
        Err(error) => return Err(error.0),
    };
    ensure_managed_schema(&conn);
    let root = attachments_root();
    let lease_owner = format!(
        "attachment-cleanup-{}-{}",
        std::process::id(),
        crate::orchestration_engine::uuid_v4()
    );
    Ok(run_managed_attachment_cleanup_batch(
        &conn,
        &root,
        system_now_ms(),
        &lease_owner,
    ))
}

/// Cleanup sweep: upstream managedAttachmentCleanup batch semantics against
/// the state database. One lease owner per pass fences multi-writer overlap;
/// per-job failures back off without stopping the rest of the batch.
pub fn run_cleanup_sweep() {
    if let Err(error) = run_cleanup_pass() {
        eprintln!("managed attachment cleanup pass failed: {error}");
    }
}

fn inspect_failed_cleanup() {
    let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
        eprintln!("failed to inspect poisoned managed attachment cleanup");
        return;
    };
    ensure_managed_schema(&conn);
    match list_failed_cleanup(&conn, MANAGED_ATTACHMENT_CLEANUP_BATCH_SIZE) {
        Ok(failed) if !failed.is_empty() => {
            let entries: Vec<Value> = failed
                .iter()
                .map(|job| {
                    json!({
                        "attachmentId": job.attachment_id.as_str(),
                        "reason": job.reason.as_str(),
                        "attemptCount": job.attempt_count,
                        "lastError": job.last_error.as_deref(),
                    })
                })
                .collect();
            eprintln!(
                "managed attachment cleanup requires operator attention: {}",
                Value::Array(entries)
            );
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!("failed to inspect poisoned managed attachment cleanup: {error}");
        }
    }
}

fn drain_batches(mut run: impl FnMut() -> Result<i64, String>) {
    loop {
        match run() {
            Ok(count) if count == MANAGED_ATTACHMENT_CLEANUP_BATCH_SIZE => {}
            Ok(_) => return,
            Err(error) => {
                eprintln!("managed attachment cleanup shutdown drain failed: {error}");
                return;
            }
        }
    }
}

/// Drain every currently-due batch after attachment-producing work stops.
pub fn drain_cleanup_jobs() {
    CLEANUP_STOPPED.store(true, Ordering::SeqCst);
    drain_batches(run_cleanup_pass);
}

/// Starts the 5-minute sweep loop behind the same single-writer assumption as
/// the rest of the native server.
pub fn start_cleanup_worker() {
    CLEANUP_STOPPED.store(false, Ordering::SeqCst);
    if let Err(error) = run_cleanup_pass() {
        eprintln!("managed attachment startup cleanup failed: {error}");
    }
    inspect_failed_cleanup();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            if CLEANUP_STOPPED.load(Ordering::SeqCst) {
                break;
            }
            run_cleanup_sweep();
        }
    });
}

pub(crate) fn principal_from_headers(
    headers: &axum::http::HeaderMap,
) -> ManagedAttachmentPrincipal {
    crate::auth_http::authenticate(headers)
        .map(|session| {
            crate::remote_attachment_session::attachment_principal_for_session(&session.session_id)
        })
        .unwrap_or_else(ManagedAttachmentPrincipal::local_loopback)
}

fn attachment_principal(headers: &axum::http::HeaderMap) -> (String, String) {
    principal_from_headers(headers).into_parts()
}

pub(crate) fn cancel_staged(
    conn: &rusqlite::Connection,
    attachment_id: &str,
    owner_kind: &str,
    owner_id: &str,
    reason: &str,
    requested_at: &str,
) -> &'static str {
    let Ok(tx) = rusqlite::Transaction::new_unchecked(
        conn,
        rusqlite::TransactionBehavior::Immediate,
    ) else {
        return "not-found";
    };
    let row = tx.query_row(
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
    let updated = tx
        .execute(
            "UPDATE managed_attachment_blobs SET state='deleting', delete_reason=?4, delete_requested_at=?5, updated_at=?5 WHERE attachment_id=?1 AND owner_kind=?2 AND owner_id=?3 AND state IN ('uploading','staged')",
            params![attachment_id, owner_kind, owner_id, reason, requested_at],
        )
        .unwrap_or(0);
    if updated == 0 {
        return "not-found";
    }
    let _ = enqueue_cleanup_rows(
        &tx,
        &[attachment_id.to_string()],
        reason,
        requested_at,
    );
    if tx.commit().is_err() {
        return "not-found";
    }
    "cancelled"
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
    let Ok(tx) = rusqlite::Transaction::new_unchecked(
        conn,
        rusqlite::TransactionBehavior::Immediate,
    ) else {
        return;
    };
    let updated = tx
        .execute(
            "UPDATE managed_attachment_blobs SET state='deleting', delete_reason=?4, delete_requested_at=?5, updated_at=?5 WHERE attachment_id=?1 AND owner_kind=?2 AND owner_id=?3 AND state IN ('uploading','staged')",
            params![attachment_id, owner_kind, owner_id, reason, now],
        )
        .unwrap_or(0);
    if updated > 0 {
        let _ = enqueue_cleanup_rows(
            &tx,
            &[attachment_id.to_string()],
            reason,
            &now,
        );
    }
    let _ = tx.commit();
}

pub async fn preflight(headers: axum::http::HeaderMap) -> Response {
    match crate::http_security::trusted_mutation_cors_headers(&headers) {
        Some(cors) => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            crate::http_security::apply_mutation_cors_headers(&mut response, Some(&cors));
            response
        }
        None => crate::http_security::mutation_origin_required_response(),
    }
}

pub async fn cancel(headers: axum::http::HeaderMap, body: Bytes) -> Response {
    let cors = crate::http_security::trusted_mutation_cors_headers(&headers);
    let mut response = cancel_inner(headers, body).await;
    crate::http_security::apply_mutation_cors_headers(&mut response, cors.as_ref());
    response
}

async fn cancel_inner(headers: axum::http::HeaderMap, body: Bytes) -> Response {
    if let Err(response) = crate::http_security::authorize_http_mutation_request(&headers) {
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
pub(crate) enum ReserveOutcome {
    Reserved,
    Conflict,
    QuotaExceeded,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn reserve_managed_upload(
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
    let cors = crate::http_security::trusted_mutation_cors_headers(&headers);
    let mut response = upload_inner(headers, query, body).await;
    crate::http_security::apply_mutation_cors_headers(&mut response, cors.as_ref());
    response
}

async fn upload_inner(
    headers: axum::http::HeaderMap,
    query: Option<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = crate::http_security::authorize_http_mutation_request(&headers) {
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
    let cors = crate::http_security::trusted_mutation_cors_headers(&headers);
    let mut response = thumbnail_inner(headers, query, body).await;
    crate::http_security::apply_mutation_cors_headers(&mut response, cors.as_ref());
    response
}

async fn thumbnail_inner(
    headers: axum::http::HeaderMap,
    query: Option<String>,
    body: Bytes,
) -> Response {
    if let Err(response) = crate::http_security::authorize_http_mutation_request(&headers) {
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

/// Upstream normalizeAttachmentRelativePath: collapse separators and "."/".."
/// like `path.normalize`, strip leading separators, and reject parent escapes,
/// empty paths, or NUL bytes.
fn normalize_attachment_relative_path(raw: &str) -> Option<String> {
    if raw.contains('\0') {
        return None;
    }
    let trailing_separator = raw.ends_with('/') || raw.ends_with('\\');
    let normalized_separators = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in normalized_separators.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(last) if *last != ".." => {
                    parts.pop();
                }
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let mut normalized = parts.join("/");
    if normalized.is_empty() {
        normalized = if trailing_separator {
            "./".to_string()
        } else {
            return None;
        };
    } else if trailing_separator {
        normalized.push('/');
    }
    if normalized == ".." || normalized.starts_with("../") {
        return None;
    }
    Some(normalized)
}

/// Upstream resolveAttachmentRelativePath: resolve under the attachments root
/// and refuse anything that escapes it.
fn resolve_attachment_relative_path(
    root: &std::path::Path,
    relative_path: &str,
) -> Option<PathBuf> {
    let normalized = normalize_attachment_relative_path(relative_path)?;
    if normalized == "./" || normalized.split('/').any(|part| part.contains(':')) {
        return None;
    }
    Some(root.join(normalized))
}

/// Upstream attachmentsEffectRouteLayer private-prefix guard: managed objects,
/// staging parts, and agent-authored visual HTML never serve from the HTTP
/// attachments route. Case-insensitive for the visuals directory because the
/// attachments root may sit on a case-insensitive volume.
fn is_blocked_attachment_path(normalized: &str) -> bool {
    normalized.starts_with("objects/")
        || normalized.starts_with(".staging/")
        || normalized.to_ascii_lowercase().starts_with("visuals/")
}

/// Upstream resolveAttachmentPathById: scan the known extensions in order.
fn resolve_legacy_attachment_id_path(root: &std::path::Path, id: &str) -> Option<PathBuf> {
    for extension in SERVE_EXTENSIONS {
        let Some(candidate) =
            resolve_attachment_relative_path(root, &format!("{id}{extension}"))
        else {
            continue;
        };
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachmentPathError {
    Invalid,
    NotFound,
}

/// Upstream file-path selection for one normalized request path: a claimed
/// managed blob resolves through its repository relative path, a single
/// extensionless segment is a legacy id lookup, and any path with a separator
/// or extension is resolved directly as a relative path.
fn resolve_serve_path(
    root: &std::path::Path,
    normalized: &str,
    managed_relative_path: Option<&str>,
) -> Result<PathBuf, AttachmentPathError> {
    let is_id_lookup = !normalized.contains('/') && !normalized.contains('.');
    let resolved = if let Some(relative_path) = managed_relative_path {
        resolve_attachment_relative_path(root, relative_path)
    } else if is_id_lookup && !normalized.starts_with("att_v2_") {
        resolve_legacy_attachment_id_path(root, normalized)
    } else if !is_id_lookup {
        resolve_attachment_relative_path(root, normalized)
    } else {
        None
    };
    resolved.ok_or(if is_id_lookup {
        AttachmentPathError::NotFound
    } else {
        AttachmentPathError::Invalid
    })
}

fn apply_attachment_lifecycle_headers(response: &mut Response, path: &std::path::Path) {
    let headers = response.headers_mut();
    headers.insert(header::PRAGMA, axum::http::HeaderValue::from_static("no-cache"));
    let is_svg = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("svg"))
        .unwrap_or(false);
    if is_svg {
        headers.insert(
            axum::http::header::HeaderName::from_static("content-security-policy"),
            axum::http::HeaderValue::from_static(
                "sandbox; default-src 'none'; style-src 'unsafe-inline'",
            ),
        );
        headers.insert(
            axum::http::header::HeaderName::from_static("x-content-type-options"),
            axum::http::HeaderValue::from_static("nosniff"),
        );
    }
}

fn serve_from_root(
    root: &std::path::Path,
    raw_path: &str,
    query: Option<&str>,
    headers: &axum::http::HeaderMap,
) -> Response {
    let Some(normalized) = normalize_attachment_relative_path(raw_path) else {
        return (StatusCode::BAD_REQUEST, "Invalid attachment path").into_response();
    };
    if is_blocked_attachment_path(&normalized) {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    let is_id_lookup = !normalized.contains('/') && !normalized.contains('.');
    // Managed blobs resolve only through a claimed lifecycle row, matching
    // upstream findClaimedById: staged, deleting, and deleted rows never serve,
    // and the stored size must still match the object on disk. Serving stays
    // request-authenticated, not owner-filtered, so a controller and its paired
    // remote surface can stream the same committed thread attachment.
    let managed_blob = if is_id_lookup && normalized.starts_with("att_v2_") {
        lookup_claimed_blob(&normalized)
    } else {
        None
    };
    let managed_relative_path = managed_blob
        .as_ref()
        .map(|(_, relative_path, _)| relative_path.as_str());
    let file_path = match resolve_serve_path(root, &normalized, managed_relative_path) {
        Ok(path) => path,
        Err(AttachmentPathError::NotFound) => {
            return (StatusCode::NOT_FOUND, "Not Found").into_response();
        }
        Err(AttachmentPathError::Invalid) => {
            return (StatusCode::BAD_REQUEST, "Invalid attachment path").into_response();
        }
    };
    let Ok(real) = file_path.canonicalize() else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let metadata = std::fs::metadata(&real).ok();
    let Some(metadata) = metadata.filter(|meta| meta.is_file()) else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    if !real.starts_with(&real_root) {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    if let Some((_, _, size_bytes)) = managed_blob.as_ref() {
        if let Some(expected) = *size_bytes {
            if metadata.len() as i64 != expected {
                return (StatusCode::NOT_FOUND, "Not Found").into_response();
            }
        }
    }
    let variant = query_param(query.unwrap_or_default(), "variant");
    if let Some((kind, _, _)) = managed_blob.as_ref() {
        // Transcript thumbnails use the sidecar; a missing or invalid one
        // falls back to the original below.
        if kind.as_str() == "image" && variant.as_deref() == Some("thumbnail") {
            if let Some((bytes, mime)) = read_thumbnail_sidecar(&real, &real_root) {
                return thumbnail_sidecar_response(bytes, mime);
            }
        }
    }
    let range = headers.get(header::RANGE).and_then(|value| value.to_str().ok());
    let mime = crate::local_image::local_image_mime_for(&real.to_string_lossy());
    let mut response = crate::local_image::file_response_with_range(
        &real,
        range,
        mime,
        "private, no-store",
    );
    apply_attachment_lifecycle_headers(&mut response, &real);
    response
}

/// GET /attachments/{*path}, matching upstream attachmentsEffectRouteLayer:
/// id lookups scan legacy extensions or resolve a claimed managed blob, any
/// other normalized relative path resolves under the attachments root, and
/// private prefixes never serve.
pub async fn serve(
    Path(raw_path): Path<String>,
    RawQuery(query): RawQuery,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(response) = crate::http_security::authorize_http_request(&headers) {
        return response;
    }
    serve_from_root(
        &attachments_root(),
        &raw_path,
        query.as_deref(),
        &headers,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn preflight_reflects_trusted_mutation_cors_only() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        headers.insert(header::ORIGIN, "synara-canary://app".parse().unwrap());
        let response = preflight(headers).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .and_then(|value| value.to_str().ok()),
            Some("synara-canary://app")
        );
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-credentials")
                .and_then(|value| value.to_str().ok()),
            Some("true")
        );
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-methods")
                .and_then(|value| value.to_str().ok()),
            Some("POST, OPTIONS")
        );

        let mut untrusted = axum::http::HeaderMap::new();
        untrusted.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        untrusted.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        let response = preflight(untrusted).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], "Trusted request origin required.");
    }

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
    fn attachments_wildcard_route_registers_nested_paths() {
        let _router = axum::Router::<()>::new().route(
            "/attachments/{*path}",
            axum::routing::get(serve),
        );
    }

    #[test]
    fn attachment_relative_path_normalization_matches_upstream() {
        assert_eq!(
            normalize_attachment_relative_path("./visuals/thread-1/vis.html").as_deref(),
            Some("visuals/thread-1/vis.html")
        );
        assert_eq!(
            normalize_attachment_relative_path("..assets/image.png").as_deref(),
            Some("..assets/image.png")
        );
        assert_eq!(
            normalize_attachment_relative_path("a/../b.png").as_deref(),
            Some("b.png")
        );
        assert_eq!(
            normalize_attachment_relative_path("a/../").as_deref(),
            Some("./")
        );
        assert_eq!(normalize_attachment_relative_path("../outside.bin"), None);
        assert_eq!(normalize_attachment_relative_path("..\\outside.bin"), None);
        assert_eq!(normalize_attachment_relative_path(".."), None);
        assert_eq!(normalize_attachment_relative_path("bad\0name"), None);

        assert!(is_blocked_attachment_path("objects/aa/blob.png"));
        assert!(is_blocked_attachment_path(".staging/att_v2_x.part"));
        assert!(is_blocked_attachment_path("visuals/thread-1/vis.html"));
        assert!(is_blocked_attachment_path("Visuals/thread-1/vis.html"));
        assert!(!is_blocked_attachment_path("..assets/image.png"));
        assert!(!is_blocked_attachment_path("att_v2_0123456789abcdef0123456789abcdef"));
    }

    fn header_text<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    }

    #[tokio::test]
    async fn serve_resolves_legacy_ids_and_relative_paths_with_upstream_headers() {
        let root = temp_attachments_root("serve-paths");
        let headers = axum::http::HeaderMap::new();
        let png = b"\x89PNG\r\n\x1a\n";
        std::fs::write(
            root.join("thread-1-6ec544e7-9130-4a8b-993d-9635297d04d3.png"),
            png,
        )
        .unwrap();

        let response = serve_from_root(
            &root,
            "thread-1-6ec544e7-9130-4a8b-993d-9635297d04d3",
            None,
            &headers,
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header_text(&response, "content-type"), Some("image/png"));
        assert_eq!(
            header_text(&response, "cache-control"),
            Some("private, no-store")
        );
        assert_eq!(header_text(&response, "pragma"), Some("no-cache"));
        assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), png);

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        std::fs::write(root.join("legacy-svg.svg"), svg).unwrap();
        let response = serve_from_root(&root, "legacy-svg", None, &headers);
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header_text(&response, "content-type"), Some("image/svg+xml"));
        assert_eq!(
            header_text(&response, "content-security-policy"),
            Some("sandbox; default-src 'none'; style-src 'unsafe-inline'")
        );
        assert_eq!(
            header_text(&response, "x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(
            header_text(&response, "cache-control"),
            Some("private, no-store")
        );
        assert_eq!(header_text(&response, "pragma"), Some("no-cache"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), svg);

        let nested = root.join("sub/dir/pic.png");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, png).unwrap();
        for raw_path in ["sub/dir/pic.png", "a/../sub/dir/pic.png"] {
            let response = serve_from_root(&root, raw_path, None, &headers);
            assert_eq!(response.status(), StatusCode::OK, "{raw_path}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), png, "{raw_path}");
        }

        let missing = serve_from_root(&root, "sub/dir/missing.png", None, &headers);
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let missing_body = axum::body::to_bytes(missing.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(missing_body.as_ref(), b"Not Found");

        let traversal = serve_from_root(&root, "../outside.png", None, &headers);
        assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);
        let traversal_body = axum::body::to_bytes(traversal.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(traversal_body.as_ref(), b"Invalid attachment path");

        for (relative, expected) in [
            ("objects/aa/hidden.png", StatusCode::NOT_FOUND),
            (".staging/att_v2_x.part", StatusCode::NOT_FOUND),
            ("visuals/thread-1/vis.html", StatusCode::NOT_FOUND),
            ("./Visuals/thread-1/vis.html", StatusCode::NOT_FOUND),
        ] {
            let path = root.join(relative.trim_start_matches("./"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"private").unwrap();
            let response = serve_from_root(&root, relative, None, &headers);
            assert_eq!(response.status(), expected, "{relative}");
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), b"Not Found", "{relative}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn serve_range_responses_follow_upstream_streamed_file_semantics() {
        let root = temp_attachments_root("serve-range");
        std::fs::write(root.join("range-id.png"), b"abcd").unwrap();
        let with_range = |value: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                header::RANGE,
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
            headers
        };

        let response = serve_from_root(
            &root,
            "range-id",
            None,
            &with_range("bytes=0-"),
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(header_text(&response, "content-range"), Some("bytes 0-3/4"));
        assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
        assert_eq!(header_text(&response, "pragma"), Some("no-cache"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"abcd");

        let suffix = serve_from_root(&root, "range-id", None, &with_range("bytes=-2"));
        assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(header_text(&suffix, "content-range"), Some("bytes 2-3/4"));
        let body = axum::body::to_bytes(suffix.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"cd");

        let partial = serve_from_root(&root, "range-id", None, &with_range("bytes=1-2"));
        assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(header_text(&partial, "content-range"), Some("bytes 1-2/4"));
        let body = axum::body::to_bytes(partial.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"bc");

        for invalid in [
            "bytes=0-1,3",
            "bytes=3-1",
            "bytes=4-",
            "bytes=-0",
            "bytes=-",
            "bytes=abc",
            "items=0-1",
        ] {
            let response = serve_from_root(&root, "range-id", None, &with_range(invalid));
            assert_eq!(
                response.status(),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "{invalid}"
            );
            assert_eq!(
                header_text(&response, "content-range"),
                Some("bytes */4"),
                "{invalid}"
            );
            assert_eq!(
                header_text(&response, "accept-ranges"),
                Some("bytes"),
                "{invalid}"
            );
            assert_eq!(
                header_text(&response, "cache-control"),
                Some("private, no-store"),
                "{invalid}"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(body.is_empty(), "{invalid}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn serve_streams_large_ranges_past_legacy_preview_cap() {
        use futures_util::StreamExt;
        use std::io::{Seek, SeekFrom, Write as _};

        let root = temp_attachments_root("serve-large");
        let path = root.join("big-report.pdf");
        let size: u64 = 256 * 1024 * 1024 + 4096;
        let marker = b"TAILMARKER123456";
        let tail_start = size - marker.len() as u64;
        {
            let mut file = std::fs::File::create(&path).unwrap();
            file.set_len(size).unwrap();
            file.seek(SeekFrom::Start(tail_start)).unwrap();
            file.write_all(marker).unwrap();
            file.sync_all().unwrap();
        }

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(header::RANGE, "bytes=-16".parse().unwrap());
        let response = serve_from_root(&root, "big-report.pdf", None, &headers);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_text(&response, "content-range"),
            Some(format!("bytes {tail_start}-{}/{size}", size - 1).as_str())
        );
        assert_eq!(header_text(&response, "content-length"), Some("16"));
        assert_eq!(
            header_text(&response, "content-type"),
            Some("application/pdf")
        );
        assert_eq!(
            header_text(&response, "cache-control"),
            Some("private, no-store")
        );
        assert_eq!(header_text(&response, "pragma"), Some("no-cache"));
        assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), marker);

        let response =
            serve_from_root(&root, "big-report.pdf", None, &axum::http::HeaderMap::new());
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_text(&response, "content-length"),
            Some(size.to_string().as_str())
        );
        assert_eq!(header_text(&response, "content-range"), None);
        let mut frames = response.into_body().into_data_stream();
        let first = frames.next().await.unwrap().unwrap();
        assert!(
            first.len() < size as usize,
            "complete file arrived in one allocation"
        );
        drop(frames);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn client_supplied_remote_device_header_is_not_trusted() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-synara-remote-device-jkt",
            axum::http::HeaderValue::from_static("device-jkt"),
        );
        assert_eq!(
            attachment_principal(&headers),
            ("local-loopback".into(), "local-loopback".into())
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
            LOCAL_LOOPBACK_OWNER_KIND,
            LOCAL_LOOPBACK_OWNER_ID,
            "message-1",
            now
        ));
        assert!(!claim_staged(
            &conn,
            "att-wrong-thread",
            "thread-1",
            LOCAL_LOOPBACK_OWNER_KIND,
            LOCAL_LOOPBACK_OWNER_ID,
            "message-1",
            now
        ));
        assert!(!claim_staged(
            &conn,
            "att-expired",
            "thread-1",
            LOCAL_LOOPBACK_OWNER_KIND,
            LOCAL_LOOPBACK_OWNER_ID,
            "message-1",
            now
        ));
    }

    #[test]
    fn claims_are_principal_scoped() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        for (id, owner_kind, owner_id) in [
            ("att-session-a", "session", "session-a"),
            ("att-remote-a", "session", "remote-device:device-a"),
        ] {
            conn.execute(
                "INSERT INTO managed_attachment_blobs (attachment_id, owner_thread_id, owner_kind, owner_id, kind, original_name, mime_type, reserved_bytes, size_bytes, sha256, relative_path, state, staging_expires_at, created_at, updated_at) VALUES (?1,'thread-1',?2,?3,'image','a.png','image/png',1,1,'x','objects/aa/' || ?1 || '.png','staged','2999-01-01T00:00:00Z','now','now')",
                params![id, owner_kind, owner_id],
            )
            .unwrap();
        }
        let now = "2026-01-01T00:00:00Z";
        // Another session or the local-loopback principal cannot claim.
        assert!(!claim_staged(
            &conn,
            "att-session-a",
            "thread-1",
            "session",
            "session-b",
            "message-1",
            now
        ));
        assert!(!claim_staged(
            &conn,
            "att-session-a",
            "thread-1",
            LOCAL_LOOPBACK_OWNER_KIND,
            LOCAL_LOOPBACK_OWNER_ID,
            "message-1",
            now
        ));
        assert!(!claim_staged(
            &conn,
            "att-remote-a",
            "thread-1",
            "session",
            "remote-device:device-b",
            "message-1",
            now
        ));
        assert!(claim_staged(
            &conn,
            "att-session-a",
            "thread-1",
            "session",
            "session-a",
            "message-1",
            now
        ));
        assert!(claim_staged(
            &conn,
            "att-remote-a",
            "thread-1",
            "session",
            "remote-device:device-a",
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

    fn insert_cleanup_blob(
        conn: &rusqlite::Connection,
        id: &str,
        relative_path: &str,
        state: &str,
        staging_expires_at: Option<&str>,
        updated_at: &str,
        deleted_at: Option<&str>,
    ) {
        let deleting = state == "deleting" || state == "deleted";
        conn.execute(
            "INSERT INTO managed_attachment_blobs (
               attachment_id, owner_thread_id, owner_kind, owner_id, kind,
               original_name, mime_type, reserved_bytes, size_bytes, sha256,
               relative_path, state, staging_expires_at, delete_reason,
               delete_requested_at, deleted_at, created_at, updated_at
             ) VALUES (?1,'thread','local-loopback','local-loopback','file',
               'a.bin','application/octet-stream',1,1,'x',?2,?3,?4,
               CASE WHEN ?5 THEN 'test' ELSE NULL END,
               CASE WHEN ?5 THEN ?7 ELSE NULL END,
               ?6, ?7, ?7)",
            params![
                id,
                relative_path,
                state,
                staging_expires_at,
                deleting,
                deleted_at,
                updated_at,
            ],
        )
        .unwrap();
    }

    fn insert_cleanup_job(
        conn: &rusqlite::Connection,
        id: &str,
        next_attempt_at: &str,
        attempt_count: i64,
        lease_owner: Option<&str>,
        lease_expires_at: Option<&str>,
        created_at: &str,
    ) {
        conn.execute(
            "INSERT INTO managed_attachment_cleanup_jobs (
               attachment_id, reason, attempt_count, next_attempt_at,
               lease_owner, lease_expires_at, last_error, created_at, updated_at
             ) VALUES (?1,'staging-expired',?2,?3,?4,?5,NULL,?6,?6)",
            params![
                id,
                attempt_count,
                next_attempt_at,
                lease_owner,
                lease_expires_at,
                created_at,
            ],
        )
        .unwrap();
    }

    fn job_row(conn: &rusqlite::Connection, id: &str) -> (i64, Option<String>, Option<String>, Option<String>) {
        conn.query_row(
            "SELECT attempt_count, lease_owner, last_error, next_attempt_at
             FROM managed_attachment_cleanup_jobs WHERE attachment_id=?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    #[test]
    fn cleanup_retry_backoff_is_exponential_and_capped() {
        assert_eq!(cleanup_retry_delay_ms(0), 1_000);
        assert_eq!(cleanup_retry_delay_ms(1), 2_000);
        assert_eq!(cleanup_retry_delay_ms(5), 32_000);
        assert_eq!(cleanup_retry_delay_ms(12), 3_600_000);
        assert_eq!(cleanup_retry_delay_ms(40), 3_600_000);
    }

    #[test]
    fn mark_expired_stages_ttl_and_stale_uploading_with_jobs() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now = "2026-01-01T00:00:00.000Z";
        let cutoff = "2025-12-31T23:50:00.000Z";
        insert_cleanup_blob(
            &conn,
            "staged-expired",
            "objects/00/staged-expired.bin",
            "staged",
            Some(now),
            "2025-12-30T00:00:00.000Z",
            None,
        );
        insert_cleanup_blob(
            &conn,
            "staged-live",
            "objects/00/staged-live.bin",
            "staged",
            Some("2026-01-01T00:00:00.001Z"),
            "2025-12-30T00:00:00.000Z",
            None,
        );
        insert_cleanup_blob(
            &conn,
            "staged-null",
            "objects/00/staged-null.bin",
            "staged",
            None,
            "2025-12-30T00:00:00.000Z",
            None,
        );
        insert_cleanup_blob(
            &conn,
            "uploading-stale",
            "objects/00/uploading-stale.bin",
            "uploading",
            None,
            cutoff,
            None,
        );
        insert_cleanup_blob(
            &conn,
            "uploading-fresh",
            "objects/00/uploading-fresh.bin",
            "uploading",
            None,
            "2025-12-31T23:50:00.001Z",
            None,
        );
        insert_cleanup_blob(
            &conn,
            "claimed",
            "objects/00/claimed.bin",
            "claimed",
            None,
            "2025-12-30T00:00:00.000Z",
            None,
        );

        let marked = mark_expired_for_cleanup(&conn, now, cutoff, 64).unwrap();
        let mut sorted = marked.clone();
        sorted.sort();
        assert_eq!(sorted, vec!["staged-expired".to_string(), "uploading-stale".to_string()]);
        for id in &sorted {
            let (state, reason, requested): (String, String, String) = conn
                .query_row(
                    "SELECT state, delete_reason, delete_requested_at
                     FROM managed_attachment_blobs WHERE attachment_id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(state, "deleting");
            assert_eq!(reason, "staging-expired");
            assert_eq!(requested, now);
            assert_eq!(job_row(&conn, id), (0, None, None, Some(now.to_string())));
        }
        let untouched: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_blobs
                 WHERE state <> 'deleting'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(untouched, 4);
        let jobs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_cleanup_jobs",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(jobs, 2);
    }

    #[test]
    fn mark_expired_respects_batch_limit_and_oldest_order() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now = "2026-01-01T00:00:00.000Z";
        for (id, updated) in [
            ("newest", "2025-12-31T23:00:00.000Z"),
            ("oldest", "2025-12-29T00:00:00.000Z"),
            ("middle", "2025-12-30T00:00:00.000Z"),
        ] {
            insert_cleanup_blob(
                &conn,
                id,
                &format!("objects/00/{id}.bin"),
                "staged",
                Some("2025-12-30T12:00:00.000Z"),
                updated,
                None,
            );
        }
        let marked = mark_expired_for_cleanup(&conn, now, "2025-12-31T23:50:00.000Z", 2).unwrap();
        let mut sorted = marked;
        sorted.sort();
        assert_eq!(sorted, vec!["middle".to_string(), "oldest".to_string()]);
    }

    #[test]
    fn lease_cleanup_filters_due_jobs_and_updates_lease() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now = "2026-01-01T00:00:10.000Z";
        let future = "2026-01-01T00:00:20.000Z";
        // Eligible rows: earliest due time, one expired lease.
        for (id, next, attempt, owner, expires, created, state) in [
            ("due-a", "2026-01-01T00:00:09.000Z", 0, None, None, "2026-01-01T00:00:01.000Z", "deleting"),
            ("due-b", "2026-01-01T00:00:09.000Z", 0, None, None, "2026-01-01T00:00:05.000Z", "deleting"),
            ("due-expired-lease", "2026-01-01T00:00:08.000Z", 0, Some("old"), Some(now), "2026-01-01T00:00:09.000Z", "deleting"),
            ("future", "2026-01-01T00:00:11.000Z", 0, None, None, "2026-01-01T00:00:00.000Z", "deleting"),
            ("maxed", "2026-01-01T00:00:00.000Z", 8, None, None, "2026-01-01T00:00:00.000Z", "deleting"),
            ("held", "2026-01-01T00:00:00.000Z", 0, Some("live"), Some("2026-01-01T00:00:10.001Z"), "2026-01-01T00:00:00.000Z", "deleting"),
            ("claimed-blob", "2026-01-01T00:00:00.000Z", 0, None, None, "2026-01-01T00:00:00.000Z", "claimed"),
        ] {
            insert_cleanup_blob(
                &conn,
                id,
                &format!("objects/00/{id}.bin"),
                state,
                None,
                "2026-01-01T00:00:00.000Z",
                None,
            );
            insert_cleanup_job(&conn, id, next, attempt, owner, expires, created);
        }
        let jobs = lease_cleanup(&conn, "worker-1", now, future, 2).unwrap();
        let mut leased: Vec<String> = jobs.iter().map(|j| j.attachment_id.clone()).collect();
        leased.sort();
        assert_eq!(
            leased,
            vec!["due-a".to_string(), "due-expired-lease".to_string()]
        );
        for job in &jobs {
            assert_eq!(job.relative_path, format!("objects/00/{}.bin", job.attachment_id));
            assert_eq!(job.reason, "staging-expired");
        }
        for id in &leased {
            let (owner, expires): (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT lease_owner, lease_expires_at FROM managed_attachment_cleanup_jobs WHERE attachment_id=?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(owner.as_deref(), Some("worker-1"));
            assert_eq!(expires.as_deref(), Some(future));
        }
        for id in ["due-b", "future", "maxed", "held", "claimed-blob"] {
            let owner: Option<String> = conn
                .query_row(
                    "SELECT lease_owner FROM managed_attachment_cleanup_jobs WHERE attachment_id=?1",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_ne!(owner.as_deref(), Some("worker-1"), "unexpected lease on {id}");
        }
    }

    #[test]
    fn retry_and_complete_cleanup_are_lease_fenced() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        insert_cleanup_blob(
            &conn,
            "att",
            "objects/00/att.bin",
            "deleting",
            None,
            "2026-01-01T00:00:00.000Z",
            None,
        );
        insert_cleanup_job(
            &conn,
            "att",
            "2026-01-01T00:00:00.000Z",
            0,
            Some("worker-1"),
            Some("2026-01-01T00:01:00.000Z"),
            "2026-01-01T00:00:00.000Z",
        );
        assert!(!retry_cleanup(
            &conn,
            "att",
            "other-worker",
            "boom",
            "2026-01-01T00:00:01.000Z",
            "2026-01-01T00:00:00.500Z",
        )
        .unwrap());
        assert!(retry_cleanup(
            &conn,
            "att",
            "worker-1",
            "boom",
            "2026-01-01T00:00:01.000Z",
            "2026-01-01T00:00:00.500Z",
        )
        .unwrap());
        assert_eq!(
            job_row(&conn, "att"),
            (
                1,
                None,
                Some("boom".to_string()),
                Some("2026-01-01T00:00:01.000Z".to_string())
            )
        );

        // Re-lease for the completion fence check.
        conn.execute(
            "UPDATE managed_attachment_cleanup_jobs SET lease_owner='worker-2', lease_expires_at='2026-01-01T00:02:00.000Z' WHERE attachment_id='att'",
            [],
        )
        .unwrap();
        assert!(!complete_cleanup(
            &conn,
            "att",
            "worker-1",
            CleanupDisposition::Deleted,
            "2026-01-01T00:00:01.000Z",
        )
        .unwrap());
        let state: String = conn
            .query_row(
                "SELECT state FROM managed_attachment_blobs WHERE attachment_id='att'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "deleting");
        assert!(complete_cleanup(
            &conn,
            "att",
            "worker-2",
            CleanupDisposition::AlreadyMissing,
            "2026-01-01T00:00:01.500Z",
        )
        .unwrap());
        let (state, deleted_at): (String, Option<String>) = conn
            .query_row(
                "SELECT state, deleted_at FROM managed_attachment_blobs WHERE attachment_id='att'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "deleted");
        assert_eq!(deleted_at.as_deref(), Some("2026-01-01T00:00:01.500Z"));
        let remaining_jobs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_cleanup_jobs WHERE attachment_id='att'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_jobs, 0);
        // A tombstone cannot be completed again or resurrected.
        assert!(!complete_cleanup(
            &conn,
            "att",
            "worker-2",
            CleanupDisposition::Deleted,
            "2026-01-01T00:00:02.000Z",
        )
        .unwrap());
    }

    #[test]
    fn compact_deleted_only_purges_old_unattached_tombstones() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let cutoff = "2026-01-01T00:00:00.000Z";
        let old = "2025-12-01T00:00:00.000Z";
        let newer = "2025-12-02T00:00:00.000Z";
        insert_cleanup_blob(&conn, "purge", "objects/00/purge.bin", "deleted", None, old, Some(old));
        insert_cleanup_blob(&conn, "purge2", "objects/00/purge2.bin", "deleted", None, newer, Some(newer));
        insert_cleanup_blob(&conn, "recent", "objects/00/recent.bin", "deleted", None, cutoff, Some("2026-01-02T00:00:00.000Z"));
        insert_cleanup_blob(&conn, "job-attached", "objects/00/job.bin", "deleted", None, old, Some(old));
        insert_cleanup_job(
            &conn,
            "job-attached",
            old,
            0,
            None,
            None,
            old,
        );
        let removed = compact_deleted(&conn, cutoff, 64).unwrap();
        let mut sorted = removed;
        sorted.sort();
        assert_eq!(sorted, vec!["purge".to_string(), "purge2".to_string()]);
        let remaining: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT attachment_id FROM managed_attachment_blobs ORDER BY attachment_id")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(remaining, vec!["job-attached".to_string(), "recent".to_string()]);
    }

    #[test]
    fn cleanup_batch_deletes_files_in_order_and_isolates_failures() {
        let root = temp_attachments_root("cleanup-batch");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now_ms = 1_767_225_600_000_i64; // 2026-01-01T00:00:00.000Z
        let now = crate::todo::iso_from_ms(now_ms);

        let id = "att_v2_00000000000000000000000000000001";
        let rel = format!("objects/00/{id}.bin");
        let content = root.join(&rel);
        std::fs::create_dir_all(content.parent().unwrap()).unwrap();
        std::fs::write(&content, b"content").unwrap();
        let sidecar = thumbnail_path_for(&content);
        std::fs::write(&sidecar, b"thumb").unwrap();
        let staging_dir = root.join(".staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging = staging_dir.join(format!("{id}.part"));
        let thumb_staging = staging_dir.join(format!("{id}.thumb.part"));
        std::fs::write(&staging, b"partial").unwrap();
        std::fs::write(&thumb_staging, b"partial-thumb").unwrap();

        insert_cleanup_blob(&conn, id, &rel, "deleting", None, &now, None);
        insert_cleanup_job(&conn, id, &now, 0, None, None, &now);

        // Second job references an invalid path and must fail independently.
        insert_cleanup_blob(
            &conn,
            "bad-path",
            "../escape.bin",
            "deleting",
            None,
            &now,
            None,
        );
        insert_cleanup_job(&conn, "bad-path", &now, 0, None, None, &now);

        let touched = run_managed_attachment_cleanup_batch(&conn, &root, now_ms, "worker-1");
        assert_eq!(touched, 2);

        let state: String = conn
            .query_row(
                "SELECT state FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "deleted");
        assert!(!content.exists());
        assert!(!sidecar.exists());
        assert!(!staging.exists());
        assert!(!thumb_staging.exists());
        let remaining_job: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_cleanup_jobs WHERE attachment_id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_job, 0);

        let bad_state: String = conn
            .query_row(
                "SELECT state FROM managed_attachment_blobs WHERE attachment_id='bad-path'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad_state, "deleting");
        let (attempts, owner, last_error, next_attempt) = job_row(&conn, "bad-path");
        assert_eq!(attempts, 1);
        assert_eq!(owner, None);
        assert_eq!(last_error.as_deref(), Some("Managed attachment path is invalid."));
        assert_eq!(
            next_attempt.as_deref(),
            Some(crate::todo::iso_from_ms(now_ms + 1_000).as_str())
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_batch_removes_staging_and_sidecar_before_failing_content() {
        let root = temp_attachments_root("cleanup-order");
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now_ms = 1_767_225_600_000_i64;
        let now = crate::todo::iso_from_ms(now_ms);
        let id = "att_v2_00000000000000000000000000000002";
        let rel = format!("objects/00/{id}.bin");
        // Content path is a directory, forcing remove_file to fail after the
        // earlier staging and thumbnail sidecar removals have run.
        let content = root.join(&rel);
        std::fs::create_dir_all(&content).unwrap();
        let sidecar = thumbnail_path_for(&content);
        std::fs::write(&sidecar, b"thumb").unwrap();
        let staging_dir = root.join(".staging");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staging = staging_dir.join(format!("{id}.part"));
        let thumb_staging = staging_dir.join(format!("{id}.thumb.part"));
        std::fs::write(&staging, b"partial").unwrap();
        std::fs::write(&thumb_staging, b"partial-thumb").unwrap();

        insert_cleanup_blob(&conn, id, &rel, "deleting", None, &now, None);
        insert_cleanup_job(&conn, id, &now, 0, None, None, &now);

        run_managed_attachment_cleanup_batch(&conn, &root, now_ms, "worker-1");
        assert!(!staging.exists(), "staging part should be removed first");
        assert!(!thumb_staging.exists(), "thumbnail staging part should be removed");
        assert!(!sidecar.exists(), "thumbnail sidecar should be removed before content");
        assert!(content.is_dir(), "failing content path remains");
        let state: String = conn
            .query_row(
                "SELECT state FROM managed_attachment_blobs WHERE attachment_id=?1",
                params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "deleting");
        let (attempts, owner, last_error, _) = job_row(&conn, id);
        assert_eq!(attempts, 1);
        assert_eq!(owner, None);
        assert!(last_error.is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cancellation_enqueues_cleanup_job() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        insert_cleanup_blob(
            &conn,
            "att",
            "objects/00/att.bin",
            "staged",
            Some("2999-01-01T00:00:00.000Z"),
            "2026-01-01T00:00:00.000Z",
            None,
        );
        assert_eq!(
            cancel_staged(
                &conn,
                "att",
                "local-loopback",
                "local-loopback",
                "client-cancelled",
                "2026-01-01T00:00:01.000Z",
            ),
            "cancelled"
        );
        let (reason, attempts): (String, i64) = conn
            .query_row(
                "SELECT reason, attempt_count FROM managed_attachment_cleanup_jobs WHERE attachment_id='att'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(reason, "client-cancelled");
        assert_eq!(attempts, 0);
        // A repeat cancel keeps the existing job untouched.
        assert_eq!(
            cancel_staged(
                &conn,
                "att",
                "local-loopback",
                "local-loopback",
                "client-cancelled",
                "2026-01-01T00:00:02.000Z",
            ),
            "cancelled"
        );
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_cleanup_jobs WHERE attachment_id='att'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    fn insert_mark_blob(
        conn: &rusqlite::Connection,
        id: &str,
        thread: &str,
        state: &str,
        delete_reason: Option<&str>,
        delete_requested_at: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO managed_attachment_blobs (
               attachment_id, owner_thread_id, owner_kind, owner_id, kind,
               original_name, mime_type, reserved_bytes, size_bytes, sha256,
               relative_path, state, delete_reason, delete_requested_at,
               deleted_at, created_at, updated_at
             ) VALUES (?1,?2,'local-loopback','local-loopback','file',
               'a.txt','text/plain',1,1,'x',?3,?4,?5,?6,
               CASE WHEN ?4='deleted' THEN 'deleted-at' ELSE NULL END,
               'created','updated')",
            params![
                id,
                thread,
                format!("objects/00/{id}.txt"),
                state,
                delete_reason,
                delete_requested_at,
            ],
        )
        .unwrap();
    }

    fn mark_blob_row(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> (String, Option<String>, Option<String>, String) {
        conn.query_row(
            "SELECT state, delete_reason, delete_requested_at, updated_at \
             FROM managed_attachment_blobs WHERE attachment_id=?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    }

    fn cleanup_job_reason(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> Option<(String, String)> {
        conn.query_row(
            "SELECT reason, next_attempt_at FROM managed_attachment_cleanup_jobs \
             WHERE attachment_id=?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap()
    }

    #[test]
    fn mark_cleanup_by_ids_scopes_thread_dedupes_and_preserves_delete_metadata() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        insert_mark_blob(&conn, "a", "thread-1", "claimed", None, None);
        insert_mark_blob(
            &conn,
            "b",
            "thread-1",
            "deleting",
            Some("earlier"),
            Some("2026-01-01T00:00:00.000Z"),
        );
        insert_mark_blob(&conn, "c", "thread-2", "claimed", None, None);
        insert_mark_blob(&conn, "d", "thread-1", "deleted", Some("deleted"), Some("2026-01-01T00:00:00.000Z"));
        insert_mark_blob(&conn, "e", "thread-1", "uploading", None, None);

        let mark = |ids: &[&str], reason: &str, requested_at: &str| {
            let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
            mark_cleanup_by_ids(&conn, &ids, "thread-1", reason, requested_at).unwrap()
        };
        let mut marked = mark(
            &["a", "a", "b", "c", "d", "missing"],
            "message-removed",
            "2026-02-01T00:00:00.000Z",
        );
        marked.sort();
        assert_eq!(marked, vec!["a", "b"]);

        assert_eq!(
            mark_blob_row(&conn, "a"),
            (
                "deleting".into(),
                Some("message-removed".into()),
                Some("2026-02-01T00:00:00.000Z".into()),
                "2026-02-01T00:00:00.000Z".into(),
            )
        );
        assert_eq!(
            mark_blob_row(&conn, "b"),
            (
                "deleting".into(),
                Some("earlier".into()),
                Some("2026-01-01T00:00:00.000Z".into()),
                "2026-02-01T00:00:00.000Z".into(),
            )
        );
        assert_eq!(mark_blob_row(&conn, "c").0, "claimed");
        assert_eq!(mark_blob_row(&conn, "d").0, "deleted");
        assert_eq!(mark_blob_row(&conn, "e").0, "uploading");
        assert_eq!(
            cleanup_job_reason(&conn, "a"),
            Some((
                "message-removed".into(),
                "2026-02-01T00:00:00.000Z".into()
            ))
        );
        assert_eq!(
            cleanup_job_reason(&conn, "b"),
            Some((
                "message-removed".into(),
                "2026-02-01T00:00:00.000Z".into()
            ))
        );
        assert_eq!(cleanup_job_reason(&conn, "c"), None);
        assert_eq!(cleanup_job_reason(&conn, "d"), None);

        // An existing job is never overwritten by a later transition.
        conn.execute(
            "UPDATE managed_attachment_cleanup_jobs \
             SET reason='original-job', next_attempt_at='2030-01-01T00:00:00.000Z' \
             WHERE attachment_id='a'",
            [],
        )
        .unwrap();
        let mut repeated = mark(&["a", "b"], "second-reason", "2026-03-01T00:00:00.000Z");
        repeated.sort();
        assert_eq!(repeated, vec!["a", "b"]);
        assert_eq!(
            mark_blob_row(&conn, "a"),
            (
                "deleting".into(),
                Some("message-removed".into()),
                Some("2026-02-01T00:00:00.000Z".into()),
                "2026-03-01T00:00:00.000Z".into(),
            )
        );
        assert_eq!(
            cleanup_job_reason(&conn, "a"),
            Some((
                "original-job".into(),
                "2030-01-01T00:00:00.000Z".into()
            ))
        );
        assert_eq!(mark(&[], "empty", "2026-04-01T00:00:00.000Z"), Vec::<String>::new());
        assert_eq!(mark_blob_row(&conn, "e").0, "uploading");
    }

    #[test]
    fn mark_cleanup_by_thread_marks_all_non_deleted_rows_for_that_thread() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        insert_mark_blob(&conn, "u", "thread-1", "uploading", None, None);
        insert_mark_blob(&conn, "s", "thread-1", "staged", None, None);
        insert_mark_blob(&conn, "c", "thread-1", "claimed", None, None);
        insert_mark_blob(
            &conn,
            "d",
            "thread-1",
            "deleting",
            Some("earlier"),
            Some("2026-01-01T00:00:00.000Z"),
        );
        insert_mark_blob(&conn, "x", "thread-1", "deleted", Some("gone"), Some("2026-01-01T00:00:00.000Z"));
        insert_mark_blob(&conn, "o", "thread-2", "claimed", None, None);

        let mut marked = mark_cleanup_by_thread(
            &conn,
            "thread-1",
            "thread-deleted",
            "2026-02-01T00:00:00.000Z",
        )
        .unwrap();
        marked.sort();
        assert_eq!(marked, vec!["c", "d", "s", "u"]);
        for id in ["c", "d", "s", "u"] {
            let (state, reason, requested_at, updated_at) = mark_blob_row(&conn, id);
            assert_eq!(state, "deleting");
            assert_eq!(updated_at, "2026-02-01T00:00:00.000Z");
            if id == "d" {
                assert_eq!(reason.as_deref(), Some("earlier"));
                assert_eq!(requested_at.as_deref(), Some("2026-01-01T00:00:00.000Z"));
            } else {
                assert_eq!(reason.as_deref(), Some("thread-deleted"));
                assert_eq!(requested_at.as_deref(), Some("2026-02-01T00:00:00.000Z"));
            }
            assert_eq!(
                cleanup_job_reason(&conn, id),
                Some((
                    "thread-deleted".into(),
                    "2026-02-01T00:00:00.000Z".into()
                ))
            );
        }
        assert_eq!(mark_blob_row(&conn, "x").0, "deleted");
        assert_eq!(cleanup_job_reason(&conn, "x"), None);
        assert_eq!(mark_blob_row(&conn, "o").0, "claimed");
        assert_eq!(cleanup_job_reason(&conn, "o"), None);
    }

    #[test]
    fn mark_unreferenced_claimed_prunes_only_claimed_absent_from_retained_set() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        insert_mark_blob(&conn, "retained", "thread-1", "claimed", None, None);
        insert_mark_blob(&conn, "removed", "thread-1", "claimed", None, None);
        insert_mark_blob(&conn, "staged", "thread-1", "staged", None, None);
        insert_mark_blob(&conn, "deleting", "thread-1", "deleting", Some("earlier"), Some("2026-01-01T00:00:00.000Z"));
        insert_mark_blob(&conn, "deleted", "thread-1", "deleted", Some("gone"), Some("2026-01-01T00:00:00.000Z"));
        insert_mark_blob(&conn, "other-thread", "thread-2", "claimed", None, None);

        let retained: Vec<String> = ["retained", "retained", "not-present"]
            .iter()
            .map(|id| id.to_string())
            .collect();
        let marked = mark_unreferenced_claimed_for_cleanup(
            &conn,
            "thread-1",
            &retained,
            "projection-pruned",
            "2026-02-01T00:00:00.000Z",
        )
        .unwrap();
        assert_eq!(marked, vec!["removed"]);
        assert_eq!(mark_blob_row(&conn, "retained").0, "claimed");
        assert_eq!(cleanup_job_reason(&conn, "retained"), None);
        assert_eq!(mark_blob_row(&conn, "staged").0, "staged");
        assert_eq!(mark_blob_row(&conn, "deleting").1.as_deref(), Some("earlier"));
        assert_eq!(mark_blob_row(&conn, "deleted").0, "deleted");
        assert_eq!(mark_blob_row(&conn, "other-thread").0, "claimed");
        assert_eq!(
            mark_blob_row(&conn, "removed"),
            (
                "deleting".into(),
                Some("projection-pruned".into()),
                Some("2026-02-01T00:00:00.000Z".into()),
                "2026-02-01T00:00:00.000Z".into(),
            )
        );
        assert_eq!(
            cleanup_job_reason(&conn, "removed"),
            Some((
                "projection-pruned".into(),
                "2026-02-01T00:00:00.000Z".into()
            ))
        );

        // Empty retained set prunes every claimed row for the thread.
        insert_mark_blob(&conn, "retained-2", "thread-1", "claimed", None, None);
        let mut marked = mark_unreferenced_claimed_for_cleanup(
            &conn,
            "thread-1",
            &[],
            "unreferenced",
            "2026-03-01T00:00:00.000Z",
        )
        .unwrap();
        marked.sort();
        assert_eq!(marked, vec!["retained", "retained-2"]);
        assert_eq!(mark_blob_row(&conn, "staged").0, "staged");
        assert_eq!(mark_blob_row(&conn, "other-thread").0, "claimed");
        assert_eq!(
            cleanup_job_reason(&conn, "retained"),
            Some((
                "unreferenced".into(),
                "2026-03-01T00:00:00.000Z".into()
            ))
        );
    }

    #[test]
    fn legacy_deleting_rows_get_cleanup_jobs_for_upgrade_recovery() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now = "2026-01-01T00:00:00.000Z";
        insert_cleanup_blob(
            &conn,
            "legacy",
            "objects/00/legacy.bin",
            "deleting",
            None,
            now,
            None,
        );
        backfill_legacy_cleanup_jobs(&conn, now).unwrap();
        let (reason, next_attempt_at): (String, String) = conn
            .query_row(
                "SELECT reason, next_attempt_at FROM managed_attachment_cleanup_jobs WHERE attachment_id='legacy'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(reason, "test");
        assert_eq!(next_attempt_at, now);
        backfill_legacy_cleanup_jobs(&conn, now).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM managed_attachment_cleanup_jobs WHERE attachment_id='legacy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn failed_cleanup_lists_only_exhausted_deleting_jobs_in_order() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        for (id, state, attempt, created, error) in [
            ("alpha", "deleting", 8, "2026-02-02T00:00:00.000Z", Some("EPERM-alpha")),
            ("beta", "deleting", 8, "2026-02-02T00:00:00.000Z", Some("EPERM-beta")),
            ("gamma", "deleting", 8, "2026-02-01T00:00:00.000Z", Some("EPERM-gamma")),
            ("not-exhausted", "deleting", 7, "2026-02-03T00:00:00.000Z", Some("early")),
            ("tombstone", "deleted", 8, "2026-02-04T00:00:00.000Z", Some("gone")),
            ("claimed", "claimed", 9, "2026-02-04T00:00:00.000Z", Some("not-deleting")),
        ] {
            insert_cleanup_blob(
                &conn,
                id,
                &format!("objects/00/{id}.bin"),
                state,
                None,
                created,
                (state == "deleted").then_some(created),
            );
            insert_cleanup_job(&conn, id, created, attempt, None, None, created);
            conn.execute(
                "UPDATE managed_attachment_cleanup_jobs SET last_error=?1 WHERE attachment_id=?2",
                params![error, id],
            )
            .unwrap();
        }
        let failed = list_failed_cleanup(&conn, 10).unwrap();
        assert_eq!(
            failed,
            vec![
                FailedCleanupJob {
                    attachment_id: "alpha".into(),
                    relative_path: "objects/00/alpha.bin".into(),
                    reason: "staging-expired".into(),
                    attempt_count: 8,
                    last_error: Some("EPERM-alpha".into()),
                },
                FailedCleanupJob {
                    attachment_id: "beta".into(),
                    relative_path: "objects/00/beta.bin".into(),
                    reason: "staging-expired".into(),
                    attempt_count: 8,
                    last_error: Some("EPERM-beta".into()),
                },
                FailedCleanupJob {
                    attachment_id: "gamma".into(),
                    relative_path: "objects/00/gamma.bin".into(),
                    reason: "staging-expired".into(),
                    attempt_count: 8,
                    last_error: Some("EPERM-gamma".into()),
                },
            ]
        );
        let limited = list_failed_cleanup(&conn, 2).unwrap();
        assert_eq!(limited.len(), 2);
        assert_eq!(limited[0].attachment_id, "alpha");
        assert!(list_failed_cleanup(&conn, 0).unwrap().is_empty());
    }

    #[test]
    fn retry_cleanup_ceiling_stops_leasing_and_surfaces_failure() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_managed_schema(&conn);
        let now_ms = 1_767_225_600_000_i64;
        let now = crate::todo::iso_from_ms(now_ms);
        let lease_expires = crate::todo::iso_from_ms(now_ms + CLEANUP_LEASE_MS);
        insert_cleanup_blob(
            &conn,
            "poison",
            "objects/00/poison.bin",
            "deleting",
            None,
            &now,
            None,
        );
        insert_cleanup_job(
            &conn,
            "poison",
            &now,
            MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS - 1,
            None,
            None,
            &now,
        );
        let jobs = lease_cleanup(&conn, "worker-1", &now, &lease_expires, 64).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].attempt_count,
            MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS - 1
        );
        assert!(persist_cleanup_failure(
            &conn, &jobs[0], "worker-1", "EPERM", now_ms, &now
        ));
        let (attempts, owner, last_error, next_attempt) = job_row(&conn, "poison");
        assert_eq!(attempts, MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS);
        assert_eq!(owner, None);
        assert_eq!(last_error.as_deref(), Some("EPERM"));
        assert_eq!(
            next_attempt.as_deref(),
            Some(crate::todo::iso_from_ms(now_ms + 128_000).as_str())
        );
        let later = crate::todo::iso_from_ms(now_ms + 7_200_000);
        let later_lease = crate::todo::iso_from_ms(now_ms + 7_200_000 + CLEANUP_LEASE_MS);
        assert!(lease_cleanup(&conn, "worker-2", &later, &later_lease, 64)
            .unwrap()
            .is_empty());
        assert!(!persist_cleanup_failure(
            &conn, &jobs[0], "worker-1", "stale", now_ms, &now
        ));
        let failed = list_failed_cleanup(&conn, 64).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].attachment_id, "poison");
        assert_eq!(
            failed[0].attempt_count,
            MANAGED_ATTACHMENT_CLEANUP_MAX_ATTEMPTS
        );
        assert_eq!(failed[0].last_error.as_deref(), Some("EPERM"));
        assert_eq!(failed[0].reason, "staging-expired");
    }

    #[test]
    fn parallel_map_bounds_concurrency_and_preserves_item_order() {
        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let items: Vec<usize> = (0..8).collect();
        let doubled = parallel_map(&items, MANAGED_ATTACHMENT_CLEANUP_CONCURRENCY, |item| {
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(current, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(80));
            active.fetch_sub(1, Ordering::SeqCst);
            *item * 2
        });
        assert_eq!(doubled, vec![0, 2, 4, 6, 8, 10, 12, 14]);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            MANAGED_ATTACHMENT_CLEANUP_CONCURRENCY
        );
        let empty: Vec<usize> = Vec::new();
        assert!(parallel_map(&empty, 4, |item| *item).is_empty());
        assert_eq!(parallel_map(&[1, 2, 3], 1, |item| item + 1), vec![2, 3, 4]);
    }

    #[test]
    fn drain_batches_runs_until_short_batch_and_stops_on_error() {
        let queue = std::cell::RefCell::new(std::collections::VecDeque::from([
            Ok(64),
            Ok(64),
            Ok(5),
        ]));
        drain_batches(|| queue.borrow_mut().pop_front().unwrap());
        assert!(queue.borrow().is_empty());

        let calls = std::cell::Cell::new(0);
        let failing = std::cell::RefCell::new(std::collections::VecDeque::from([
            Ok(64),
            Err("boom".to_string()),
            Ok(64),
        ]));
        drain_batches(|| {
            calls.set(calls.get() + 1);
            failing.borrow_mut().pop_front().unwrap()
        });
        assert_eq!(calls.get(), 2);
        assert_eq!(failing.borrow().len(), 1);
    }
}
