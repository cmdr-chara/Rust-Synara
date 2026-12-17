//! Local preview-file serving for `/api/local-image`, lean slice of upstream
//! localImageFiles.ts. Security invariants preserved exactly: only files inside
//! an allowlisted root are served, the decision uses the realpath of both file
//! and root (symlink escapes fail closed), the extension allowlist matches
//! upstream shared/localPreviewFiles.ts, and bytes never come from inline
//! payloads. Grants are validated against the same realpath-issued token store
//! as workspace file access. Codex generated-image roots include the ambient
//! home, the Synara overlay, and every configured Codex provider-instance home;
//! those roots remain image-only as upstream requires.

use axum::{
    body::Body,
    extract::RawQuery,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

const IMAGE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp",
];
const VIDEO_EXTENSIONS: &[&str] = &[".mp4", ".webm", ".mov", ".m4v"];
const PDF_EXTENSIONS: &[&str] = &[".pdf"];
/// Chunk size for streamed file responses. Per-request memory stays bounded
/// regardless of file size, matching upstream's file stream instead of loading
/// the whole file into a single buffer.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

fn lower_extension(path: &str) -> Option<String> {
    let dot = path.rfind('.')?;
    Some(path[dot..].to_lowercase())
}

fn is_supported_preview(path: &str) -> bool {
    let Some(ext) = lower_extension(path) else {
        return false;
    };
    IMAGE_EXTENSIONS.contains(&ext.as_str())
        || VIDEO_EXTENSIONS.contains(&ext.as_str())
        || PDF_EXTENSIONS.contains(&ext.as_str())
}

pub(crate) fn local_image_mime_for(path: &str) -> &'static str {
    mime_for(path)
}

fn mime_for(path: &str) -> &'static str {
    match lower_extension(path).as_deref().unwrap_or("") {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".svg" => "image/svg+xml",
        ".webp" => "image/webp",
        ".avif" => "image/avif",
        ".bmp" => "image/bmp",
        ".ico" => "image/x-icon",
        ".tiff" => "image/tiff",
        ".heic" => "image/heic",
        ".heif" => "image/heif",
        ".mp4" | ".m4v" => "video/mp4",
        ".webm" => "video/webm",
        ".mov" => "video/quicktime",
        ".pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// Range-aware streamed file response shared by `/api/local-image` and
/// `/attachments`. Semantics match upstream streamedFileResponse: `bytes=a-b`,
/// `bytes=a-`, `bytes=-suffix`, any unsatisfiable/malformed range answers 416
/// with `Content-Range: bytes */size`, a satisfiable Range always answers 206
/// with `Content-Range`, `Accept-Ranges: bytes` is on every response, and the
/// body is streamed from disk in bounded chunks without a size cap.
pub(crate) fn file_response_with_range(
    path: &Path,
    range_header: Option<&str>,
    content_type: &str,
    cache_control: &str,
) -> Response {
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut start: u64 = 0;
    let mut end: u64 = size.saturating_sub(1);
    if let Some(range) = range_header {
        let parsed = parse_byte_range(range, size);
        let Some((parsed_start, parsed_end)) = parsed else {
            return range_not_satisfiable(size, cache_control);
        };
        start = parsed_start;
        end = parsed_end;
        if start > end || start >= size {
            return range_not_satisfiable(size, cache_control);
        }
    }
    let length = if size == 0 { 0 } else { end - start + 1 };
    let status = if range_header.is_some() {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let body = if length == 0 {
        Body::empty()
    } else {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(_) => return StatusCode::NOT_FOUND.into_response(),
        };
        if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
            return StatusCode::NOT_FOUND.into_response();
        }
        Body::from_stream(stream_file_range(tokio::fs::File::from_std(file), length))
    };
    let mut response = axum::response::Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, length)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ACCEPT_RANGES, "bytes");
    if status == StatusCode::PARTIAL_CONTENT {
        response = response.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    response
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Streams exactly `length` bytes in chunks; a read error aborts the response
/// stream like upstream's file stream, and EOF ends it early.
fn stream_file_range(
    file: tokio::fs::File,
    length: u64,
) -> impl stream::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    stream::unfold((file, length), |(mut file, remaining)| async move {
        if remaining == 0 {
            return None;
        }
        let want = remaining.min(STREAM_CHUNK_BYTES as u64) as usize;
        let mut buffer = vec![0u8; want];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                let next_remaining = remaining - read as u64;
                Some((
                    Ok(axum::body::Bytes::from(buffer)),
                    (
                        file,
                        if next_remaining == 0 {
                            0
                        } else {
                            next_remaining
                        },
                    ),
                ))
            }
            Err(error) => Some((Err(error), (file, 0))),
        }
    })
}

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

fn parse_byte_range(range: &str, size: u64) -> Option<(u64, u64)> {
    let spec = range.strip_prefix("bytes=")?;
    let (first, second) = spec.split_once('-')?;
    if second.contains('-') {
        return None;
    }
    if first.is_empty() && second.is_empty() {
        return None;
    }
    if !first.bytes().all(|byte| byte.is_ascii_digit())
        || !second.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let end_cap = size.saturating_sub(1);
    if first.is_empty() {
        let suffix = second.parse::<u64>().ok()?;
        if suffix > MAX_SAFE_INTEGER {
            return None;
        }
        return Some((size.saturating_sub(suffix), end_cap));
    }
    let start = first.parse::<u64>().ok()?;
    if start > MAX_SAFE_INTEGER {
        return None;
    }
    let end = if second.is_empty() {
        end_cap
    } else {
        let explicit_end = second.parse::<u64>().ok()?;
        if explicit_end > MAX_SAFE_INTEGER {
            return None;
        }
        explicit_end.min(end_cap)
    };
    Some((start, end))
}

fn range_not_satisfiable(size: u64, cache_control: &str) -> Response {
    (
        StatusCode::RANGE_NOT_SATISFIABLE,
        [
            (header::CONTENT_RANGE, format!("bytes */{size}")),
            (header::ACCEPT_RANGES, "bytes".to_string()),
            (header::CACHE_CONTROL, cache_control.to_string()),
        ],
    )
        .into_response()
}

fn is_inside(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn realpath(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Allowlisted roots for one request: the workspace cwd, the scratch
/// workspaces root (sessions without a project), and every generated-images
/// root this server can legitimately serve (default codex home, CODEX_HOME
/// override, and the per-instance overlay beneath SYNARA_HOME).
fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        let marker = current.join(".git");
        if marker.is_dir() || marker.is_file() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn temporary_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let tmp = std::env::temp_dir();
    if let Some(real) = realpath(&tmp) {
        roots.push(real);
    }
    if cfg!(target_os = "macos") {
        if let Some(real) = realpath(Path::new("/tmp")) {
            if !roots.contains(&real) {
                roots.push(real);
            }
        }
    }
    roots
}

fn allowlisted_roots(cwd: Option<&str>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(cwd) = cwd {
        if let Some(real) = realpath(Path::new(cwd)) {
            // Upstream resolves the workspace root as the git root of the cwd,
            // so previews work anywhere in the enclosing checkout.
            if let Some(git_root) = find_git_root(&real) {
                if let Some(real_root) = realpath(&git_root) {
                    roots.push(real_root);
                }
            }
            roots.push(real);
        }
    }
    for temp in temporary_roots() {
        let scratch = temp.join("synara-scratch-workspaces");
        if let Some(real) = realpath(&scratch) {
            roots.push(real);
        }
    }
    if let Ok(home) = std::env::var("SYNARA_HOME") {
        if let Some(real) = realpath(&Path::new(&home).join("scratch-workspaces")) {
            roots.push(real);
        }
    }
    roots
}

fn codex_generated_roots() -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    let mut push_home = |home: PathBuf| {
        if !homes.contains(&home) {
            homes.push(home);
        }
    };
    if let Ok(ch) = std::env::var("CODEX_HOME") {
        if !ch.trim().is_empty() {
            push_home(PathBuf::from(ch));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        push_home(Path::new(&home).join(".codex"));
    }
    if let Ok(home) = std::env::var("SYNARA_HOME") {
        push_home(Path::new(&home).join("codex-home-overlay"));
    }
    let settings = crate::server_settings::current();
    for instance in crate::provider_instances::derive_instances(&settings) {
        if instance.driver != "codex" || !instance.enabled {
            continue;
        }
        if let Some(home) = crate::provider_instances::instance_home_path(&instance) {
            push_home(PathBuf::from(home));
        }
        for (key, value) in crate::provider_instances::instance_start_environment(&instance) {
            if key == "CODEX_HOME" && !value.trim().is_empty() {
                push_home(PathBuf::from(value));
            }
        }
    }
    homes
        .into_iter()
        .filter_map(|home| realpath(&home.join("generated_images")))
        .collect()
}

fn is_video(path: &str) -> bool {
    lower_extension(path)
        .map(|e| VIDEO_EXTENSIONS.contains(&e.as_str()))
        .unwrap_or(false)
}

fn is_image(path: &str) -> bool {
    lower_extension(path)
        .map(|e| IMAGE_EXTENSIONS.contains(&e.as_str()))
        .unwrap_or(false)
}

fn resolve_allowed_with_grant(
    requested: &str,
    cwd: Option<&str>,
    grant: Option<&str>,
) -> Option<(PathBuf, u64)> {
    if requested.is_empty() || requested.contains('\0') || !is_supported_preview(requested) {
        return None;
    }
    let is_absolute = Path::new(requested).is_absolute();
    let resolved = if is_absolute {
        PathBuf::from(requested)
    } else {
        Path::new(cwd?).join(requested)
    };
    let real = realpath(&resolved)?;
    if !is_supported_preview(real.to_str()?) {
        return None;
    }
    let meta = std::fs::metadata(&real).ok()?;
    if !meta.is_file() {
        return None;
    }
    let real_str = real.to_str()?;
    let roots = allowlisted_roots(cwd);
    if roots.iter().any(|root| is_inside(&real, root)) {
        return Some((real, meta.len()));
    }
    // Opt-in absolute local preview with a live grant — the file panel uses
    // this for intentional previews outside the workspace (e.g. Downloads).
    // Exact upstream shape: absolute path + grant bound to this realpath.
    if is_absolute {
        if let Some(token) = grant {
            if crate::projects_fileops::resolve_grant_real_path(token).as_deref()
                == Some(real.as_path())
            {
                return Some((real, meta.len()));
            }
        }
    }
    // Temp roots serve images and videos (agent tools write recordings such
    // as simulator-*.mp4 to the temp dir); they never serve documents. Codex
    // generated-image roots are stricter and serve images only.
    if is_image(real_str) || is_video(real_str) {
        let temp_roots = temporary_roots();
        if temp_roots.iter().any(|root| is_inside(&real, root)) {
            return Some((real, meta.len()));
        }
    }
    if is_image(real_str) {
        let generated_roots = codex_generated_roots();
        if generated_roots.iter().any(|root| is_inside(&real, root)) {
            return Some((real, meta.len()));
        }
    }
    None
}

fn resolve_allowed(requested: &str, cwd: Option<&str>) -> Option<(PathBuf, u64)> {
    resolve_allowed_with_grant(requested, cwd, None)
}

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

fn query_param<'a>(query: &'a str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

pub async fn local_image(RawQuery(query): RawQuery, headers: axum::http::HeaderMap) -> Response {
    if let Err(response) = crate::http_security::authorize_http_request(&headers) {
        return response;
    }
    let query = query.unwrap_or_default();
    let path_param = query_param(&query, "path");
    let cwd_param = query_param(&query, "cwd");
    let Some(requested) = path_param
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let grant_param = query_param(&query, "grant");
    let Some((real, _len)) =
        resolve_allowed_with_grant(requested, cwd_param.as_deref(), grant_param.as_deref())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !real.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    file_response_with_range(
        &real,
        range,
        mime_for(real.to_str().unwrap_or("")),
        "private, no-store",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn temp_preview_path(label: &str, extension: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "synara-local-image-{label}-{}.{extension}",
            crate::orchestration_engine::uuid_v4()
        ))
    }

    fn header_text<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    }

    #[test]
    fn rejects_unsupported_extension() {
        assert!(resolve_allowed("/etc/passwd", None).is_none());
        assert!(resolve_allowed("/tmp/evil.sh", None).is_none());
    }

    #[test]
    fn rejects_null_bytes_and_empty() {
        assert!(resolve_allowed("/tmp/a.png\0x", None).is_none());
        assert!(resolve_allowed("", None).is_none());
    }

    #[test]
    fn supported_extensions_match_upstream() {
        assert!(is_supported_preview("/x/a.png"));
        assert!(is_supported_preview("/x/b.webp"));
        assert!(is_supported_preview("/x/c.mp4"));
        assert!(is_supported_preview("/x/d.pdf"));
        assert!(!is_supported_preview("/x/e.txt"));
        assert!(!is_supported_preview("/x/f"));
    }

    #[tokio::test]
    async fn streams_file_in_bounded_chunks_without_full_file_buffer() {
        let path = temp_preview_path("chunked", "png");
        let size = STREAM_CHUNK_BYTES * 5 + 123;
        let bytes: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();

        let response = file_response_with_range(&path, None, "image/png", "private, max-age=60");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_text(&response, "content-length"),
            Some(size.to_string().as_str())
        );
        assert_eq!(header_text(&response, "content-type"), Some("image/png"));
        assert_eq!(
            header_text(&response, "cache-control"),
            Some("private, max-age=60")
        );
        assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
        assert_eq!(header_text(&response, "content-range"), None);

        let mut frames = response.into_body().into_data_stream();
        let mut frame_count = 0usize;
        let mut assembled = Vec::with_capacity(size);
        while let Some(frame) = frames.next().await {
            let chunk = frame.unwrap();
            assert!(
                chunk.len() <= STREAM_CHUNK_BYTES,
                "chunk of {} bytes exceeds stream chunk budget",
                chunk.len()
            );
            assert!(
                chunk.len() < size,
                "complete file arrived in one allocation"
            );
            frame_count += 1;
            assembled.extend_from_slice(&chunk);
        }
        assert!(frame_count > 1, "expected a multi-chunk stream");
        assert_eq!(assembled, bytes);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn serves_files_past_legacy_preview_cap_with_exact_ranges() {
        use std::io::Write as _;

        let path = temp_preview_path("large-range", "pdf");
        let size: u64 = 256 * 1024 * 1024 + 4096;
        let marker = b"TAILMARKER123456";
        {
            let mut file = std::fs::File::create(&path).unwrap();
            file.set_len(size).unwrap();
            file.seek(SeekFrom::Start(size - marker.len() as u64))
                .unwrap();
            file.write_all(marker).unwrap();
            file.sync_all().unwrap();
        }
        let tail_start = size - marker.len() as u64;

        // Resolver no longer rejects oversized previews (upstream relies on streaming).
        let parent = path.parent().unwrap().to_str().unwrap().to_string();
        assert!(resolve_allowed_with_grant(path.to_str().unwrap(), Some(&parent), None).is_some());

        // Full response headers without draining the whole body.
        let full = file_response_with_range(&path, None, "application/pdf", "private, no-store");
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(
            header_text(&full, "content-length"),
            Some(size.to_string().as_str())
        );
        assert_eq!(header_text(&full, "content-type"), Some("application/pdf"));
        assert_eq!(header_text(&full, "accept-ranges"), Some("bytes"));
        assert_eq!(header_text(&full, "content-range"), None);
        let mut full_frames = full.into_body().into_data_stream();
        let first = full_frames.next().await.unwrap().unwrap();
        assert_eq!(first.len(), STREAM_CHUNK_BYTES);
        assert!(first.iter().all(|byte| *byte == 0));
        drop(full_frames);

        // Open-ended range at the tail of a file larger than the legacy 256 MiB cap.
        let open_ended = format!("bytes={tail_start}-");
        let response = file_response_with_range(
            &path,
            Some(&open_ended),
            "application/pdf",
            "private, no-store",
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_text(&response, "content-range"),
            Some(format!("bytes {tail_start}-{}/{size}", size - 1).as_str())
        );
        assert_eq!(
            header_text(&response, "content-length"),
            Some(marker.len().to_string().as_str())
        );
        assert_eq!(
            header_text(&response, "content-type"),
            Some("application/pdf")
        );
        assert_eq!(
            header_text(&response, "cache-control"),
            Some("private, no-store")
        );
        assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), marker);

        // Suffix range maps to the same tail bytes.
        let suffix = file_response_with_range(
            &path,
            Some(&format!("bytes=-{}", marker.len())),
            "application/pdf",
            "private, no-store",
        );
        assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_text(&suffix, "content-range"),
            Some(format!("bytes {tail_start}-{}/{size}", size - 1).as_str())
        );
        assert_eq!(
            header_text(&suffix, "content-length"),
            Some(marker.len().to_string().as_str())
        );
        let body = axum::body::to_bytes(suffix.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), marker);

        // Explicit range crossing the end of the file.
        let explicit = format!("bytes={}-{}", tail_start, size);
        let clamped = file_response_with_range(
            &path,
            Some(&explicit),
            "application/pdf",
            "private, no-store",
        );
        assert_eq!(clamped.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_text(&clamped, "content-range"),
            Some(format!("bytes {tail_start}-{}/{size}", size - 1).as_str())
        );
        assert_eq!(
            header_text(&clamped, "content-length"),
            Some(marker.len().to_string().as_str())
        );
        let body = axum::body::to_bytes(clamped.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), marker);

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn empty_file_and_range_semantics_match_upstream() {
        let path = temp_preview_path("empty", "png");
        std::fs::write(&path, b"").unwrap();

        let response = file_response_with_range(&path, None, "image/png", "private, max-age=60");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(header_text(&response, "content-length"), Some("0"));
        assert_eq!(header_text(&response, "content-type"), Some("image/png"));
        assert_eq!(
            header_text(&response, "cache-control"),
            Some("private, max-age=60")
        );
        assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
        assert_eq!(header_text(&response, "content-range"), None);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.is_empty());

        for range in ["bytes=0-", "bytes=-1", "bytes=-0", "bytes=0-0", "bytes=1-"] {
            let response =
                file_response_with_range(&path, Some(range), "image/png", "private, max-age=60");
            assert_eq!(
                response.status(),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "{range}"
            );
            assert_eq!(
                header_text(&response, "content-range"),
                Some("bytes */0"),
                "{range}"
            );
            assert_eq!(header_text(&response, "accept-ranges"), Some("bytes"));
            assert_eq!(
                header_text(&response, "cache-control"),
                Some("private, max-age=60")
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(body.is_empty(), "{range}");
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_file_returns_not_found() {
        let path = temp_preview_path("missing", "png");
        let response = file_response_with_range(&path, None, "image/png", "private, no-store");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
