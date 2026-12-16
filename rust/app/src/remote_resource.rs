//! Remote resource gateway, port of upstream remoteTransport/resourceGateway.ts
//! and resourceProxy.ts. Remote devices fetch host resources (attachments,
//! workspace previews, favicons, voice upload) through the tunnel as plain
//! inner HTTP requests carrying a DPoP-bound session credential. The resource
//! manifest is the only route selector — there is no caller-supplied URL.
//!
//! Principled deviation: upstream re-bridges into the local server with a
//! short-lived bearer lease because the tunnel terminated in a separate
//! process context from session auth. Here the tunnel terminates inside the
//! server itself, and the loopback surface is already trusted, so the gateway
//! forwards the byte stream to 127.0.0.1 with strictly rebuilt headers —
//! the same header discipline, one fewer credential hop.

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const REMOTE_RESOURCE_PATH: &str = "/v2/resource";
pub const MAX_REMOTE_RESOURCE_METADATA_BYTES: usize = 16 * 1024;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_VOICE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: u64 = crate::attachments_http::ATTACHMENT_THUMBNAIL_MAX_BYTES as u64;

fn encode_uri_component(value: &str) -> String {
    // JavaScript encodeURIComponent semantics: unreserved characters plus
    // ! ~ * ' ( ) survive; everything else is UTF-8 percent-encoded.
    let mut out = String::new();
    for byte in value.bytes() {
        let keep = matches!(byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'
            | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn presentation_url(environment_id: &str, encoded_reference: &str) -> String {
    format!(
        "synara://remote/{}{}/{}",
        encode_uri_component(environment_id),
        REMOTE_RESOURCE_PATH,
        encode_uri_component(encoded_reference)
    )
}

fn url_encode_param(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        let keep =
            matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub struct ResourceRoute {
    pub path: String,
    pub method: &'static str,
    pub max_body_bytes: u64,
}

/// The manifest mapping, exactly upstream's remoteResourceRoute. Returns the
/// loopback path (with query), method and upload body cap for a resource.
pub fn resource_route(resource: &Value) -> Result<ResourceRoute, String> {
    let str_of = |key: &str| resource.get(key).and_then(Value::as_str).unwrap_or("");
    let kind = str_of("kind");
    let mut max_body_bytes = 0u64;
    let mut path = match kind {
        "attachment" => {
            let id = str_of("attachmentId");
            if id.is_empty() {
                return Err("attachment id missing".to_string());
            }
            let path = format!("/attachments/{}", url_encode_param(id));
            match resource.get("variant") {
                None | Some(Value::Null) => path,
                Some(Value::String(variant)) if variant == "thumbnail" => {
                    format!("{path}?variant=thumbnail")
                }
                Some(_) => return Err("invalid attachment variant".to_string()),
            }
        }
        "attachment-upload" => {
            let attachment_type = str_of("type");
            max_body_bytes = if attachment_type == "image" {
                MAX_IMAGE_BYTES
            } else {
                MAX_FILE_BYTES
            };
            format!(
                "/api/attachments/upload?threadId={}&type={}&name={}&mimeType={}",
                url_encode_param(str_of("threadId")),
                url_encode_param(attachment_type),
                url_encode_param(str_of("name")),
                url_encode_param(str_of("mimeType")),
            )
        }
        "attachment-cancel" => {
            max_body_bytes = 4096;
            "/api/attachments/cancel".to_string()
        }
        "attachment-thumbnail-upload" => {
            max_body_bytes = MAX_THUMBNAIL_BYTES;
            format!(
                "/api/attachments/thumbnail?threadId={}&attachmentId={}",
                url_encode_param(str_of("threadId")),
                url_encode_param(str_of("attachmentId")),
            )
        }
        "workspace-preview" => {
            let mut query = format!("path={}", url_encode_param(str_of("path")));
            for key in ["cwd", "grant"] {
                let value = str_of(key);
                if !value.is_empty() {
                    query.push_str(&format!("&{key}={}", url_encode_param(value)));
                }
            }
            if let Some(revision) = resource.get("revision").and_then(Value::as_u64) {
                query.push_str(&format!("&v={revision}"));
            }
            if resource.get("download").and_then(Value::as_bool) == Some(true) {
                query.push_str("&download=1");
            }
            format!("/api/local-image?{query}")
        }
        "thread-export" => format!(
            "/api/thread-export?threadId={}",
            url_encode_param(str_of("threadId"))
        ),
        "project-favicon" => format!(
            "/api/project-favicon?cwd={}&fallback=none",
            url_encode_param(str_of("cwd"))
        ),
        "site-favicon" => format!(
            "/api/site-favicon?domain={}",
            url_encode_param(str_of("domain"))
        ),
        "editor-icon" => format!(
            "/api/editor-icon?id={}",
            url_encode_param(str_of("editorId"))
        ),
        "voice-upload" => {
            max_body_bytes = MAX_VOICE_BYTES;
            let mut query = format!(
                "provider={}&cwd={}&mimeType={}&sampleRateHz={}&durationMs={}",
                url_encode_param(str_of("provider")),
                url_encode_param(str_of("cwd")),
                url_encode_param(str_of("mimeType")),
                url_encode_param(str_of("sampleRateHz")),
                url_encode_param(str_of("durationMs")),
            );
            let instance = str_of("providerInstanceId");
            if !instance.is_empty() {
                query.push_str(&format!(
                    "&providerInstanceId={}",
                    url_encode_param(instance)
                ));
            }
            let thread = str_of("threadId");
            if !thread.is_empty() {
                query.push_str(&format!("&threadId={}", url_encode_param(thread)));
            }
            format!("/api/voice/transcribe?{query}")
        }
        _ => return Err("unknown resource kind".to_string()),
    };
    let method: &'static str = if max_body_bytes > 0 { "POST" } else { "GET" };
    if kind == "attachment" || kind == "workspace-preview" {
        // GET routes
    }
    let _ = &mut path;
    Ok(ResourceRoute {
        path,
        method,
        max_body_bytes,
    })
}

pub struct InnerRequestHead {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl InnerRequestHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Reads an inner HTTP request head from the TLS stream. Returns None when the
/// stream ends or the head is malformed beyond salvage.
pub async fn read_inner_head<S>(stream: &mut S) -> Option<InnerRequestHead>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        if stream.read_exact(&mut byte).await.is_err() {
            return None;
        }
        head.push(byte[0]);
        if head.len() > 64 * 1024 {
            return None;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    Some(InnerRequestHead {
        method,
        path,
        headers,
    })
}

/// Validates a resource request and returns the decoded reference JSON plus
/// the exact encoded reference string as it appeared in the query. Mirrors
/// upstream: single reference parameter, no foreign keys, metadata cap.
fn extract_reference(path: &str) -> Result<(String, Value), String> {
    let (pathname, query) = path.split_once('?').unwrap_or((path, ""));
    if pathname != REMOTE_RESOURCE_PATH {
        return Err("invalid resource endpoint".to_string());
    }
    let mut reference: Option<String> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key != "reference" {
            return Err("invalid resource endpoint".to_string());
        }
        if reference.is_some() {
            return Err("invalid resource endpoint".to_string());
        }
        reference = Some(percent_decode(value));
    }
    let encoded = reference.ok_or_else(|| "invalid resource endpoint".to_string())?;
    if encoded.len() > MAX_REMOTE_RESOURCE_METADATA_BYTES {
        return Err("resource metadata exceeds limit".to_string());
    }
    let parsed: Value =
        serde_json::from_str(&encoded).map_err(|_| "resource metadata is not JSON".to_string())?;
    Ok((encoded, parsed))
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() + 1 && index + 2 <= bytes.len() - 1 + 1 {
            if index + 2 < bytes.len() + 1 {
                let hex = std::str::from_utf8(&bytes[index + 1..bytes.len().min(index + 3)]);
                if let Ok(hex) = hex {
                    if let Ok(number) = u8::from_str_radix(hex, 16) {
                        out.push(number);
                        index += 3;
                        continue;
                    }
                }
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Rebuilds request headers across the trust boundary, exactly upstream's
/// resourceRequestHeaders: only range, content-length and content-type may
/// cross; cookies and credentials never do.
fn rebuild_headers(
    head: &InnerRequestHead,
    max_body_bytes: u64,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    if let Some(range) = head.header("range") {
        let valid = {
            let body = range.strip_prefix("bytes=").unwrap_or("");
            let mut halves = body.split('-');
            let start = halves.next().unwrap_or("");
            let end = halves.next().unwrap_or("");
            halves.next().is_none()
                && (start.chars().all(|c| c.is_ascii_digit()) || start.is_empty())
                && (end.chars().all(|c| c.is_ascii_digit()) || end.is_empty())
                && !(start.is_empty() && end.is_empty())
        };
        if max_body_bytes > 0 || !valid {
            return Err("only one valid byte range is supported".to_string());
        }
        out.push(("range".to_string(), range.to_string()));
    }
    if let Some(length) = head.header("content-length") {
        let parsed: u64 = length
            .parse()
            .map_err(|_| "resource request body exceeds limit".to_string())?;
        if parsed > max_body_bytes {
            return Err("resource request body exceeds limit".to_string());
        }
        out.push(("content-length".to_string(), length.to_string()));
    }
    if max_body_bytes > 0 {
        let content_type = head
            .header("content-type")
            .ok_or_else(|| "resource content type is required".to_string())?;
        if content_type.len() > 256 || content_type.contains(['\r', '\n']) {
            return Err("resource content type is required".to_string());
        }
        out.push(("content-type".to_string(), content_type.to_string()));
    }
    Ok(out)
}

async fn write_refusal<S>(stream: &mut S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let body = "Remote resource request refused";
    let response = format!(
        "HTTP/1.1 403 Forbidden\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CloseRequest {
    Signaled(crate::remote_sessions::SessionClose),
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RelayEnd {
    Completed,
    Closed(CloseRequest),
    Expired,
    Io,
}

struct ResourceStreamLifecycle {
    session_id: Option<String>,
    lease: Option<crate::remote_attachment_session::BoundRemoteLease>,
}

impl ResourceStreamLifecycle {
    fn new(session_id: String) -> Self {
        Self {
            session_id: Some(session_id),
            lease: None,
        }
    }

    fn install_lease(&mut self, lease: crate::remote_attachment_session::BoundRemoteLease) {
        self.lease = Some(lease);
    }

    fn lease_token(&self) -> String {
        self.lease
            .as_ref()
            .map(|lease| lease.token().to_string())
            .unwrap_or_default()
    }

    fn cleanup(&mut self) {
        if let Some(session_id) = self.session_id.take() {
            crate::remote_sessions::remove(&session_id);
        }
        drop(self.lease.take());
    }
}

impl Drop for ResourceStreamLifecycle {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn close_requested(
    close_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::remote_sessions::SessionClose>,
) -> Option<CloseRequest> {
    match close_rx.try_recv() {
        Ok(close) => Some(CloseRequest::Signaled(close)),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => None,
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
            Some(CloseRequest::Disconnected)
        }
    }
}

async fn wait_for<F>(
    future: F,
    close_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::remote_sessions::SessionClose>,
    deadline: tokio::time::Instant,
) -> Result<F::Output, RelayEnd>
where
    F: std::future::Future,
{
    tokio::select! {
        signal = close_rx.recv() => Err(RelayEnd::Closed(match signal {
            Some(close) => CloseRequest::Signaled(close),
            None => CloseRequest::Disconnected,
        })),
        output = tokio::time::timeout_at(deadline, future) => match output {
            Ok(value) => Ok(value),
            Err(_) => Err(RelayEnd::Expired),
        },
    }
}

async fn relay_exchange<S, L>(
    stream: &mut S,
    loopback: &mut L,
    upload_remaining: u64,
    close_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::remote_sessions::SessionClose>,
    deadline: tokio::time::Instant,
) -> RelayEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
    L: AsyncRead + AsyncWrite + Unpin,
{
    let mut remaining = upload_remaining;
    let mut chunk = [0u8; 16 * 1024];
    while remaining > 0 {
        let take = remaining.min(chunk.len() as u64) as usize;
        match wait_for(stream.read_exact(&mut chunk[..take]), close_rx, deadline).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return RelayEnd::Io,
            Err(stop) => return stop,
        }
        match wait_for(loopback.write_all(&chunk[..take]), close_rx, deadline).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return RelayEnd::Io,
            Err(stop) => return stop,
        }
        remaining -= take as u64;
    }
    let mut response_buf = [0u8; 16 * 1024];
    loop {
        let count = match wait_for(loopback.read(&mut response_buf), close_rx, deadline).await {
            Ok(Ok(0)) => return RelayEnd::Completed,
            Ok(Ok(count)) => count,
            Ok(Err(_)) => return RelayEnd::Io,
            Err(stop) => return stop,
        };
        match wait_for(stream.write_all(&response_buf[..count]), close_rx, deadline).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return RelayEnd::Io,
            Err(stop) => return stop,
        }
    }
}

fn authorize_resource_trust(
    secrets_dir: &str,
    scope: &crate::remote_attachment_session::RemoteAttachmentScope,
) -> Result<(), String> {
    let conn = crate::remote_pairing::open()?;
    let trust_scope = crate::remote_pairing::local_scope(secrets_dir, &scope.environment_id)
        .ok_or_else(|| "scope unavailable".to_string())?;
    if trust_scope.root_fingerprint != scope.root_fingerprint {
        return Err("device approval is missing or revoked on this host".to_string());
    }
    crate::remote_pairing::authorize_trusted_device(
        &conn,
        &trust_scope,
        &scope.user_id,
        &scope.device_jkt,
        Some(scope.trust_generation),
    )?;
    Ok(())
}

/// Serves one inner `/v2/resource` request: validate, verify the credential,
/// check trust, then stream the exchange with the loopback surface. Returns
/// after the response is fully relayed. Any refusal answers 403 like upstream.
pub async fn serve_resource<S>(stream: &mut S, head: InnerRequestHead, listening_port: u16)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = serve_resource_inner(stream, head, listening_port).await;
}

async fn serve_resource_inner<S>(
    stream: &mut S,
    head: InnerRequestHead,
    listening_port: u16,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let state_dir = crate::todo::state_dir();
    let secrets_dir = format!("{state_dir}/secrets");
    let environment_id = crate::server_env::environment_id(&state_dir).unwrap_or_default();
    let validated = (
        || -> Result<
            (
                ResourceRoute,
                crate::remote_attachment_session::RemoteAttachmentScope,
                u64,
            ),
            String,
        > {
            let (encoded, reference) = extract_reference(&head.path)?;
            let claimed_env = reference
                .get("environmentId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if claimed_env != environment_id {
                return Err("wrong resource environment".to_string());
            }
            let resource = reference
                .get("resource")
                .cloned()
                .ok_or_else(|| "resource missing".to_string())?;
            let route = resource_route(&resource)?;
            if head.method != route.method {
                return Err("wrong resource method".to_string());
            }
            let authorization = head
                .header("authorization")
                .ok_or_else(|| "missing resource authorization".to_string())?;
            let credential = authorization
                .strip_prefix("DPoP ")
                .ok_or_else(|| "missing resource authorization".to_string())?;
            let dpop = head
                .header("dpop")
                .ok_or_else(|| "missing resource authorization".to_string())?;
            let identity_path = crate::host_identity::host_identity_path(&secrets_dir);
            let identity = crate::host_identity::read_host_identity(&identity_path)?
                .ok_or_else(|| "host identity missing".to_string())?;
            let htu = presentation_url(&environment_id, &encoded);
            let verified = crate::host_auth_verify::verify_session_credential(
                credential,
                dpop,
                &identity,
                &environment_id,
                1,
                &htu,
                route.method,
                None,
            )?;
            let conn = crate::remote_pairing::open()?;
            let trust_scope = crate::remote_pairing::local_scope(&secrets_dir, &environment_id)
                .ok_or_else(|| "scope unavailable".to_string())?;
            crate::remote_pairing::authorize_trusted_device(
                &conn,
                &trust_scope,
                &verified.user_id,
                &verified.device_jkt,
                Some(verified.trust_generation),
            )?;
            let attachment_scope =
                crate::remote_attachment_session::RemoteAttachmentScope {
                    environment_id: environment_id.clone(),
                    root_fingerprint: trust_scope.root_fingerprint.clone(),
                    user_id: verified.user_id.clone(),
                    device_jkt: verified.device_jkt.clone(),
                    trust_generation: verified.trust_generation,
                };
            Ok((route, attachment_scope, verified.expires_at_seconds))
        }
    )();

    let (route, attachment_scope, expires_at_seconds) = match validated {
        Ok(value) => value,
        Err(_) => {
            write_refusal(stream).await;
            return Ok(());
        }
    };
    if !crate::remote_authorization::admit_remote().await {
        write_refusal(stream).await;
        return Ok(());
    }

    let mut headers = match rebuild_headers(&head, route.max_body_bytes) {
        Ok(value) => value,
        Err(_) => {
            write_refusal(stream).await;
            return Ok(());
        }
    };

    let (session_id, mut close_rx) = crate::remote_sessions::add(
        &attachment_scope.device_jkt,
        &attachment_scope.user_id,
        "direct",
        expires_at_seconds,
    );
    let mut lifecycle = ResourceStreamLifecycle::new(session_id);

    if close_requested(&mut close_rx).is_some() {
        lifecycle.cleanup();
        return Ok(());
    }
    if authorize_resource_trust(&secrets_dir, &attachment_scope).is_err() {
        let closed = close_requested(&mut close_rx);
        lifecycle.cleanup();
        if closed.is_none() {
            write_refusal(stream).await;
        }
        return Ok(());
    }
    if close_requested(&mut close_rx).is_some() {
        lifecycle.cleanup();
        return Ok(());
    }

    let ttl_ms = crate::remote_attachment_session::remaining_credential_ttl_ms(
        expires_at_seconds,
        1000,
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(ttl_ms);
    let lease_subject = attachment_scope.user_id.clone();
    let remote_lease = match crate::remote_attachment_session::issue_bound_remote_lease(
        &lease_subject,
        ttl_ms,
        "Synara remote resource",
        attachment_scope,
    ) {
        Some(lease) => lease,
        None => {
            let closed = close_requested(&mut close_rx);
            lifecycle.cleanup();
            if closed.is_none() {
                write_refusal(stream).await;
            }
            return Ok(());
        }
    };
    lifecycle.install_lease(remote_lease);

    if close_requested(&mut close_rx).is_some() || tokio::time::Instant::now() >= deadline {
        lifecycle.cleanup();
        return Ok(());
    }

    headers.push((
        "authorization".to_string(),
        format!("Bearer {}", lifecycle.lease_token()),
    ));
    headers.push((
        "origin".to_string(),
        format!("http://127.0.0.1:{listening_port}"),
    ));

    let mut loopback = match wait_for(
        tokio::net::TcpStream::connect(("127.0.0.1", listening_port)),
        &mut close_rx,
        deadline,
    )
    .await
    {
        Ok(Ok(connection)) => connection,
        Ok(Err(_)) => {
            lifecycle.cleanup();
            write_refusal(stream).await;
            return Ok(());
        }
        Err(_) => {
            lifecycle.cleanup();
            return Ok(());
        }
    };

    let mut forwarded = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
        head.method, route.path, listening_port
    );
    for (name, value) in &headers {
        forwarded.push_str(&format!("{name}: {value}\r\n"));
    }
    forwarded.push_str("\r\n");
    match wait_for(
        loopback.write_all(forwarded.as_bytes()),
        &mut close_rx,
        deadline,
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            lifecycle.cleanup();
            write_refusal(stream).await;
            return Ok(());
        }
        Err(_) => {
            lifecycle.cleanup();
            return Ok(());
        }
    }

    // Stream the bounded upload body across, then relay the response verbatim.
    let content_length: u64 = head
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let _ = relay_exchange(
        stream,
        &mut loopback,
        content_length,
        &mut close_rx,
        deadline,
    )
    .await;
    lifecycle.cleanup();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_uri_component_matches_javascript() {
        assert_eq!(encode_uri_component("a b"), "a%20b");
        assert_eq!(encode_uri_component("{\"a\":1}"), "%7B%22a%22%3A1%7D");
        assert_eq!(encode_uri_component("!'()*-._~"), "!'()*-._~");
        assert_eq!(encode_uri_component("/path?x=1"), "%2Fpath%3Fx%3D1");
    }

    #[test]
    fn presentation_url_shape() {
        let url = presentation_url("env-1", "{\"environmentId\":\"env-1\"}");
        assert!(url.starts_with("synara://remote/env-1/v2/resource/"));
        assert!(url.contains("%7B"));
    }

    #[test]
    fn extract_reference_validates_endpoint() {
        let path = "/v2/resource?reference=%7B%22environmentId%22%3A%22e%22%7D";
        let (decoded, parsed) = extract_reference(path).expect("valid");
        assert_eq!(decoded, "{\"environmentId\":\"e\"}");
        assert_eq!(parsed["environmentId"], "e");
        assert!(extract_reference("/v2/resource").is_err());
        assert!(extract_reference("/v2/resource?reference=%7B%7D&other=1").is_err());
        assert!(extract_reference("/elsewhere?reference=%7B%7D").is_err());
    }

    #[test]
    fn route_manifest_covers_every_kind() {
        let attachment = serde_json::json!({"kind": "attachment", "attachmentId": "a1"});
        let route = resource_route(&attachment).expect("attachment");
        assert_eq!(route.path, "/attachments/a1");
        assert_eq!(route.method, "GET");
        assert_eq!(route.max_body_bytes, 0);

        let upload = serde_json::json!({
            "kind": "attachment-upload", "threadId": "t", "type": "image",
            "name": "n", "mimeType": "image/png"
        });
        let route = resource_route(&upload).expect("upload");
        assert_eq!(route.method, "POST");
        assert_eq!(route.max_body_bytes, MAX_IMAGE_BYTES);

        let file_upload = serde_json::json!({
            "kind": "attachment-upload", "threadId": "t", "type": "file",
            "name": "n", "mimeType": "text/plain"
        });
        assert_eq!(
            resource_route(&file_upload).expect("upload").max_body_bytes,
            MAX_FILE_BYTES
        );

        let voice = serde_json::json!({
            "kind": "voice-upload", "provider": "p", "cwd": "/x", "mimeType": "audio/wav",
            "sampleRateHz": "24000", "durationMs": "100"
        });
        let route = resource_route(&voice).expect("voice");
        assert_eq!(route.max_body_bytes, MAX_VOICE_BYTES);
        assert!(route.path.starts_with("/api/voice/transcribe?"));

        assert!(resource_route(&serde_json::json!({"kind": "bogus"})).is_err());
    }

    #[test]
    fn route_manifest_supports_attachment_thumbnails() {
        let attachment_id = "att_v2_0123456789abcdef0123456789abcdef";
        let variant = serde_json::json!({
            "kind": "attachment",
            "attachmentId": attachment_id,
            "variant": "thumbnail",
        });
        let route = resource_route(&variant).expect("thumbnail variant");
        assert_eq!(
            route.path,
            format!("/attachments/{attachment_id}?variant=thumbnail")
        );
        assert_eq!(route.method, "GET");
        assert_eq!(route.max_body_bytes, 0);

        let plain = serde_json::json!({"kind": "attachment", "attachmentId": attachment_id});
        assert_eq!(
            resource_route(&plain).expect("plain attachment").path,
            format!("/attachments/{attachment_id}")
        );
        assert!(
            resource_route(&serde_json::json!({
                "kind": "attachment",
                "attachmentId": attachment_id,
                "variant": "x",
            }))
            .is_err()
        );

        let thread_id = "ios:78B2F93C-528C-4AC3-A6E3-FD448E82695C:thread";
        let upload = serde_json::json!({
            "kind": "attachment-thumbnail-upload",
            "threadId": thread_id,
            "attachmentId": attachment_id,
        });
        let route = resource_route(&upload).expect("thumbnail upload");
        assert_eq!(route.method, "POST");
        assert_eq!(route.max_body_bytes, 256 * 1024);
        assert_eq!(
            route.path,
            format!(
                "/api/attachments/thumbnail?threadId={}&attachmentId={}",
                url_encode_param(thread_id),
                attachment_id,
            )
        );
    }

    #[test]
    fn rebuild_headers_strips_credentials() {
        let head = InnerRequestHead {
            method: "GET".to_string(),
            path: "/v2/resource?reference=x".to_string(),
            headers: vec![
                ("authorization".to_string(), "DPoP secret".to_string()),
                ("cookie".to_string(), "session=abc".to_string()),
                (
                    "x-synara-remote-device-jkt".to_string(),
                    "forged-device".to_string(),
                ),
                ("range".to_string(), "bytes=0-100".to_string()),
            ],
        };
        let rebuilt = rebuild_headers(&head, 0).expect("headers");
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].0, "range");
        assert!(
            rebuilt
                .iter()
                .all(|(name, _)| {
                    name != "cookie"
                        && name != "authorization"
                        && name != "x-synara-remote-device-jkt"
                })
        );
    }

    #[test]
    fn rebuild_headers_rejects_oversized_body() {
        let head = InnerRequestHead {
            method: "POST".to_string(),
            path: String::new(),
            headers: vec![
                ("content-length".to_string(), "99999999".to_string()),
                ("content-type".to_string(), "text/plain".to_string()),
            ],
        };
        assert!(rebuild_headers(&head, 4096).is_err());
    }

    #[test]
    fn close_requested_carries_reason_and_detects_disconnect() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<
            crate::remote_sessions::SessionClose,
        >();
        assert!(close_requested(&mut rx).is_none());
        let close = crate::remote_sessions::SessionClose::new(
            crate::remote_sessions::HOST_SESSION_CLOSE_REVOKED,
            "device revoked on host",
        );
        tx.send(close.clone()).unwrap();
        assert_eq!(close_requested(&mut rx), Some(CloseRequest::Signaled(close)));
        drop(tx);
        assert_eq!(close_requested(&mut rx), Some(CloseRequest::Disconnected));
    }

    #[test]
    fn resource_session_lifecycle_removes_session_on_cleanup() {
        let _guard = crate::remote_sessions::test_lock();
        let device_jkt = format!(
            "resource-jkt-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let (id, mut close_rx) =
            crate::remote_sessions::add(&device_jkt, "user-1", "direct", u64::MAX);
        let mut lifecycle = ResourceStreamLifecycle::new(id.clone());
        assert!(
            crate::remote_sessions::list()
                .iter()
                .any(|session| session["id"] == id)
        );
        crate::remote_sessions::close_for_device(&device_jkt);
        assert_eq!(
            close_rx.try_recv().ok(),
            Some(crate::remote_sessions::SessionClose::new(
                crate::remote_sessions::HOST_SESSION_CLOSE_REVOKED,
                "device revoked on host"
            ))
        );
        lifecycle.cleanup();
        assert!(
            !crate::remote_sessions::list()
                .iter()
                .any(|session| session["id"] == id)
        );
        lifecycle.cleanup();
    }

    #[test]
    fn resource_session_lifecycle_follows_environment_close_or_close_all() {
        let _guard = crate::remote_sessions::test_lock();
        let device_jkt = format!(
            "resource-reset-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let (id, mut close_rx) =
            crate::remote_sessions::add(&device_jkt, "user-1", "resource", u64::MAX);
        let mut lifecycle = ResourceStreamLifecycle::new(id.clone());
        assert!(crate::remote_sessions::list()
            .iter()
            .any(|session| session["id"] == id));
        crate::remote_sessions::close_all();
        assert_eq!(
            close_rx.try_recv().ok(),
            Some(crate::remote_sessions::SessionClose::new(
                crate::remote_sessions::REMOTE_SESSION_RESTART_CLOSE_CODE,
                "host connectivity stopped"
            ))
        );
        assert!(!crate::remote_sessions::list()
            .iter()
            .any(|session| session["id"] == id));
        lifecycle.cleanup();
        lifecycle.cleanup();
    }

    #[test]
    fn resource_session_lifecycle_follows_credential_expiry_and_authorization_change() {
        let _guard = crate::remote_sessions::test_lock();
        let expired_jkt = format!(
            "resource-expired-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let (expired_id, mut expired_rx) =
            crate::remote_sessions::add(&expired_jkt, "user-1", "direct", 1_800_000_000);
        let mut expired_lifecycle = ResourceStreamLifecycle::new(expired_id.clone());
        crate::remote_sessions::drop_expired(1_800_000_000);
        assert_eq!(
            expired_rx.try_recv().ok(),
            Some(crate::remote_sessions::SessionClose::new(
                crate::remote_sessions::REMOTE_SESSION_RESTART_CLOSE_CODE,
                "credential expired"
            ))
        );
        assert!(!crate::remote_sessions::list()
            .iter()
            .any(|session| session["id"] == expired_id));
        expired_lifecycle.cleanup();
        expired_lifecycle.cleanup();

        let changed_jkt = format!(
            "resource-changed-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let (changed_id, mut changed_rx) =
            crate::remote_sessions::add(&changed_jkt, "member", "relay", u64::MAX);
        let mut changed_lifecycle = ResourceStreamLifecycle::new(changed_id.clone());
        crate::remote_sessions::reverify(&crate::remote_sessions::AuthorizationSnapshot {
            discoverable: false,
            owner_user_id: "owner".to_string(),
            owner_in_org: true,
            revoked_device_jkts: Vec::new(),
        });
        assert_eq!(
            changed_rx.try_recv().ok(),
            Some(crate::remote_sessions::SessionClose::new(
                crate::remote_sessions::HOST_SESSION_CLOSE_REVOKED,
                "host authorization changed"
            ))
        );
        assert!(!crate::remote_sessions::list()
            .iter()
            .any(|session| session["id"] == changed_id));
        changed_lifecycle.cleanup();
        changed_lifecycle.cleanup();
    }

    #[tokio::test]
    async fn relay_exchange_streams_upload_and_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upload = b"upload-bytes".to_vec();
        let response = b"HTTP/1.1 200 OK\r\n\r\npayload".to_vec();
        let (mut remote, mut gateway_stream) = tokio::io::duplex(1024);
        let (mut gateway_loopback, mut local) = tokio::io::duplex(1024);
        let (_close_tx, mut close_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::remote_sessions::SessionClose>();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let relay = relay_exchange(
            &mut gateway_stream,
            &mut gateway_loopback,
            upload.len() as u64,
            &mut close_rx,
            deadline,
        );
        let client = async {
            remote.write_all(&upload).await.unwrap();
            let mut body = vec![0u8; response.len()];
            remote.read_exact(&mut body).await.unwrap();
            assert_eq!(body, response);
        };
        let local_server = async {
            let mut received = vec![0u8; upload.len()];
            local.read_exact(&mut received).await.unwrap();
            assert_eq!(received, upload);
            local.write_all(&response).await.unwrap();
            local.shutdown().await.unwrap();
        };
        let (outcome, _, _) = tokio::join!(relay, client, local_server);
        assert_eq!(outcome, RelayEnd::Completed);
    }

    #[tokio::test]
    async fn relay_exchange_stops_on_device_close_signal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let first = b"HTTP/1.1 200 OK\r\n\r\nfirst".to_vec();
        let (mut remote, mut gateway_stream) = tokio::io::duplex(1024);
        let (mut gateway_loopback, mut local) = tokio::io::duplex(1024);
        local.write_all(&first).await.unwrap();
        let (close_tx, mut close_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::remote_sessions::SessionClose>();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let relay = relay_exchange(
            &mut gateway_stream,
            &mut gateway_loopback,
            0,
            &mut close_rx,
            deadline,
        );
        let driver = async {
            let mut received = vec![0u8; first.len()];
            remote.read_exact(&mut received).await.unwrap();
            assert_eq!(received, first);
            close_tx
                .send(crate::remote_sessions::SessionClose::new(
                    crate::remote_sessions::HOST_SESSION_CLOSE_REVOKED,
                    "device revoked on host",
                ))
                .unwrap();
        };
        let (outcome, _) = tokio::join!(relay, driver);
        assert_eq!(
            outcome,
            RelayEnd::Closed(CloseRequest::Signaled(
                crate::remote_sessions::SessionClose::new(
                    crate::remote_sessions::HOST_SESSION_CLOSE_REVOKED,
                    "device revoked on host"
                )
            ))
        );
    }

    #[tokio::test]
    async fn relay_exchange_stops_at_credential_expiry() {
        let (_remote, mut gateway_stream) = tokio::io::duplex(1024);
        let (mut gateway_loopback, _local) = tokio::io::duplex(1024);
        let (_close_tx, mut close_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::remote_sessions::SessionClose>();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(25);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            relay_exchange(
                &mut gateway_stream,
                &mut gateway_loopback,
                0,
                &mut close_rx,
                deadline,
            ),
        )
        .await
        .expect("relay deadline");
        assert_eq!(outcome, RelayEnd::Expired);
    }
}
