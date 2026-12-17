//! Auth HTTP surface, lean port of upstream http.ts auth routes over
//! auth_sessions tokens. Exact wire shapes from packages/contracts/auth.ts.
//! The bootstrap credential is seeded at boot into the secrets directory —
//! the local desktop shell reads it directly, matching the local trust model;
//! upstream's in-memory seeded grant map is the same mechanism one process
//! earlier. Remote-access hardening (rate limits, device keys) is a
//! documented gap.

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::params;
use serde_json::{Value, json};

use crate::auth_sessions;
use crate::orchestration_engine::{open_state_rw, uuid_v4};

const PAIRING_TOKEN_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const PAIRING_TOKEN_LENGTH: usize = 12;

/// Upstream `AUTH_JSON_BODY_MAX_BYTES`: every auth JSON body is capped at
/// 16 KiB before decoding, whether the length is declared or streamed.
const AUTH_JSON_BODY_MAX_BYTES: usize = 16 * 1024;
const REQUEST_BODY_TOO_LARGE_ERROR: &str = "Request body too large.";
const INVALID_BOOTSTRAP_PAYLOAD_ERROR: &str = "Invalid bootstrap payload.";
const INVALID_PAIRING_CREDENTIAL_PAYLOAD_ERROR: &str = "Invalid pairing credential payload.";
const INVALID_REVOKE_PAIRING_LINK_PAYLOAD_ERROR: &str = "Invalid revoke pairing link payload.";
const INVALID_REVOKE_CLIENT_PAYLOAD_ERROR: &str = "Invalid revoke client payload.";

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::projects_fileops::iso8601(secs)
}

fn iso_plus_ms(ms: u64) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        + ms / 1000;
    crate::projects_fileops::iso8601(secs)
}

fn generate_pairing_token() -> String {
    crate::os_random::random_bytes(PAIRING_TOKEN_LENGTH)
        .iter()
        .map(|b| PAIRING_TOKEN_ALPHABET[(b % 32) as usize] as char)
        .collect()
}

const DEFAULT_SERVER_HOST: &str = "127.0.0.1";
const DEFAULT_SERVER_PORT: u16 = 8080;

fn resolve_session_cookie_name(desktop_mode: bool, port: u16) -> String {
    if desktop_mode {
        format!("synara_session_{port}")
    } else {
        "synara_session".to_string()
    }
}

fn is_wildcard_host(host: Option<&str>) -> bool {
    matches!(host, Some("0.0.0.0") | Some("::") | Some("[::]"))
}

fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return true;
    };
    if host.is_empty() {
        return true;
    }
    let normalized = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    matches!(normalized, "localhost" | "127.0.0.1" | "::1")
}

/// Upstream `ServerAuthPolicy.getDescriptor`: policy comes from runtime mode
/// and bind reachability, and the bootstrap/session methods plus cookie name
/// follow from it.
fn resolve_auth_descriptor(desktop_mode: bool, host: Option<&str>, port: u16) -> Value {
    let remote_reachable = is_wildcard_host(host) || !is_loopback_host(host);
    let policy = match (desktop_mode, remote_reachable) {
        (true, false) => "desktop-managed-local",
        (_, true) => "remote-reachable",
        (false, false) => "loopback-browser",
    };
    let bootstrap_methods = if policy == "desktop-managed-local" {
        vec!["desktop-bootstrap"]
    } else if desktop_mode && policy == "remote-reachable" {
        vec!["desktop-bootstrap", "one-time-token"]
    } else {
        vec!["one-time-token"]
    };
    json!({
        "policy": policy,
        "bootstrapMethods": bootstrap_methods,
        "sessionMethods": ["browser-session-cookie", "bearer-session-token"],
        "sessionCookieName": resolve_session_cookie_name(desktop_mode, port),
    })
}

/// Raw startup inputs, mirroring upstream `ServerConfig` host/port/mode and
/// the remote-access variables that feed `ServerAuthPolicy` plus the auth
/// surface (`isTrustedLocalServerToken`, secure cookies, WebSocket admission).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StartupAccessInputs {
    mode: Option<String>,
    host: Option<String>,
    port: Option<String>,
    auth_token: Option<String>,
    public_url: Option<String>,
    ssh_forward_port: Option<String>,
}

/// Resolved auth-facing startup access state. Rune configures its listener with
/// `PORT`, `SYNARA_HOST` and `SYNARA_MODE`; resolving them together here keeps
/// the descriptor and cookies tied to the actual process configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StartupAccess {
    desktop_mode: bool,
    host: String,
    port: u16,
    auth_token: Option<String>,
    public_url: Option<String>,
    ssh_forward_port: Option<u16>,
}

fn non_empty_input(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn parse_port_input(value: Option<String>) -> Option<u16> {
    value.and_then(|text| text.trim().parse::<u16>().ok())
}

/// Upstream CLI `--auth-token` / `--token` overrides `SYNARA_AUTH_TOKEN`.
fn cli_auth_token(args: &[String]) -> Option<String> {
    let mut found = None;
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--auth-token" || arg == "--token" {
            if let Some(value) = args.get(index + 1) {
                found = Some(value.clone());
                index += 1;
            }
        } else if let Some(value) = arg.strip_prefix("--auth-token=") {
            found = Some(value.to_string());
        } else if let Some(value) = arg.strip_prefix("--token=") {
            found = Some(value.to_string());
        }
        index += 1;
    }
    non_empty_input(found)
}

impl StartupAccess {
    fn resolve(inputs: StartupAccessInputs) -> Self {
        let desktop_mode = inputs.mode.as_deref() == Some("desktop");
        let host = non_empty_input(inputs.host)
            .map(|host| host.trim().to_string())
            .unwrap_or_else(|| DEFAULT_SERVER_HOST.to_string());
        let port = parse_port_input(inputs.port).unwrap_or(DEFAULT_SERVER_PORT);
        let auth_token = non_empty_input(inputs.auth_token);
        let public_url = non_empty_input(inputs.public_url).map(|url| url.trim().to_string());
        let ssh_forward_port = parse_port_input(inputs.ssh_forward_port);
        Self {
            desktop_mode,
            host,
            port,
            auth_token,
            public_url,
            ssh_forward_port,
        }
    }

    fn from_process() -> Self {
        let args: Vec<String> = std::env::args().collect();
        let auth_token = cli_auth_token(&args)
            .or_else(|| non_empty_input(std::env::var("SYNARA_AUTH_TOKEN").ok()));
        Self::resolve(StartupAccessInputs {
            mode: std::env::var("SYNARA_MODE").ok(),
            host: std::env::var("SYNARA_HOST").ok(),
            port: std::env::var("PORT").ok(),
            auth_token,
            public_url: std::env::var("SYNARA_PUBLIC_URL").ok(),
            ssh_forward_port: std::env::var("SYNARA_SSH_FORWARD_PORT").ok(),
        })
    }

    fn auth_descriptor(&self) -> Value {
        resolve_auth_descriptor(self.desktop_mode, Some(self.host.as_str()), self.port)
    }

    fn session_cookie_name(&self) -> String {
        resolve_session_cookie_name(self.desktop_mode, self.port)
    }

    fn cookie_secure(&self) -> bool {
        self.public_url.is_some()
    }

    /// Upstream `requiresWebSocketAuthentication`: any explicit remote-access
    /// input or non-loopback host withdraws implicit local trust.
    fn requires_websocket_authentication(&self) -> bool {
        self.auth_token.is_some()
            || self.public_url.is_some()
            || !is_loopback_host(Some(self.host.as_str()))
            || self.ssh_forward_port.is_some()
    }

    /// Upstream `isTrustedLocalServerToken`: the private server token is local
    /// bootstrap authority only for a loopback server with no public URL.
    /// Callers additionally require desktop mode.
    fn is_trusted_local_server_token(&self, token: Option<&str>) -> bool {
        let Some(expected) = self.auth_token.as_deref() else {
            return false;
        };
        if expected.trim().is_empty() {
            return false;
        }
        let Some(token) = token else {
            return false;
        };
        crate::auth_sessions::timing_safe_equal(expected.as_bytes(), token.as_bytes())
            && is_loopback_host(Some(self.host.as_str()))
            && self.public_url.is_none()
    }
}

fn startup_access() -> StartupAccess {
    StartupAccess::from_process()
}

fn auth_descriptor() -> Value {
    startup_access().auth_descriptor()
}

pub fn session_cookie_name() -> String {
    startup_access().session_cookie_name()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialSource {
    Bearer,
    Cookie,
}

fn session_cookie_token(headers: &HeaderMap, cookie_name: &str) -> Option<String> {
    let mut found = None;
    for header in headers.get_all(header::COOKIE) {
        let Ok(cookie_header) = header.to_str() else {
            continue;
        };
        for part in cookie_header.split(';') {
            let Some((name, value)) = part.trim().split_once('=') else {
                continue;
            };
            if name.trim() != cookie_name {
                continue;
            }
            let value = value.trim();
            found = (!value.is_empty()).then(|| value.to_string());
        }
    }
    found
}

fn extract_session_token(headers: &HeaderMap) -> Option<(String, CredentialSource)> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = auth.strip_prefix("Bearer ") {
            let token = token.trim();
            if !token.is_empty() {
                return Some((token.to_string(), CredentialSource::Bearer));
            }
        }
    }
    session_cookie_token(headers, &session_cookie_name())
        .map(|token| (token, CredentialSource::Cookie))
}

/// Credential provenance for an HTTP request, matching upstream
/// `bearerToken ? "bearer" : "cookie"`.
pub(crate) fn credential_source_for_request(headers: &HeaderMap) -> CredentialSource {
    extract_session_token(headers)
        .map(|(_, source)| source)
        .unwrap_or(CredentialSource::Cookie)
}

pub(crate) struct AuthenticatedSession {
    pub(crate) session_id: String,
    pub(crate) role: String,
    pub(crate) method: String,
    pub(crate) access_origin: Option<String>,
    pub(crate) credential_source: CredentialSource,
    pub(crate) expires_at: Option<String>,
}

/// Validates the request session: token cryptographic validity plus the
/// session row still active (not revoked, not expired) — mirroring upstream
/// authenticateRequest.
pub(crate) fn authenticate(headers: &HeaderMap) -> Option<AuthenticatedSession> {
    let (token, credential_source) = extract_session_token(headers)?;
    let claims = auth_sessions::verify_token(&token)?;
    if claims.kind != "session" {
        return None;
    }
    let (Some(claim_role), Some(claim_method)) = (claims.role.clone(), claims.method.clone())
    else {
        return None;
    };
    let conn = open_state_rw().ok()?;
    let now = now_iso();
    let expires_at = iso_from_millis(claims.expires_at_ms);
    conn.query_row(
        "SELECT session_id, access_origin FROM auth_sessions WHERE session_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
        params![claims.session_id, now],
        |r| {
            Ok(AuthenticatedSession {
                session_id: r.get(0)?,
                role: claim_role.clone(),
                method: claim_method.clone(),
                access_origin: r.get(1)?,
                credential_source,
                expires_at: Some(expires_at),
            })
        },
    )
    .ok()
}

/// Validates a short-lived websocket ticket and the still-active session row
/// it points at. Unlike `authenticate`, which accepts long-lived session
/// cookies/bearer tokens, this is the credential browsers use for upgrades.
pub(crate) fn authenticate_websocket_ticket(token: &str) -> Option<AuthenticatedSession> {
    let claims = auth_sessions::verify_token(token)?;
    if claims.kind != "websocket" || !auth_sessions::consume_websocket_ticket(&claims) {
        return None;
    }
    let conn = open_state_rw().ok()?;
    let now = now_iso();
    conn.query_row(
        "SELECT session_id, role, method, access_origin, expires_at FROM auth_sessions WHERE session_id = ?1 AND revoked_at IS NULL AND expires_at > ?2",
        params![claims.session_id, now],
        |r| {
            let expires_at: String = r.get(4)?;
            Ok(AuthenticatedSession {
                session_id: r.get(0)?,
                role: r.get(1)?,
                method: r.get(2)?,
                access_origin: r.get(3)?,
                credential_source: CredentialSource::Cookie,
                expires_at: Some(
                    iso_millis(&expires_at)
                        .map(iso_from_millis)
                        .unwrap_or(expires_at),
                ),
            })
        },
    )
    .ok()
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

const OWNER_MANAGE_NETWORK_ACCESS_ERROR: &str = "Only owner sessions can manage network access.";

fn owner_manage_network_access_rejection(session: &AuthenticatedSession) -> Option<Response> {
    if session.role == "owner" {
        None
    } else {
        Some(json_response(
            StatusCode::FORBIDDEN,
            json!({"error": OWNER_MANAGE_NETWORK_ACCESS_ERROR}),
        ))
    }
}

fn invalid_payload_response(message: &str) -> Response {
    json_response(StatusCode::BAD_REQUEST, json!({ "error": message }))
}

fn body_too_large_response() -> Response {
    json_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({ "error": REQUEST_BODY_TOO_LARGE_ERROR }),
    )
}

/// Upstream `readEffectJson`: reject a declared `content-length` above the
/// auth cap before reading, then treat a buffered body above the cap the same
/// way (covers absent or chunked length).
fn auth_json_body_exceeds_limit(headers: &HeaderMap, body: &[u8]) -> bool {
    let declared_exceeds = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .is_some_and(|length| length.is_finite() && length > AUTH_JSON_BODY_MAX_BYTES as f64);
    declared_exceeds || body.len() > AUTH_JSON_BODY_MAX_BYTES
}

/// Upstream `decodeBootstrapInput`: a JSON object with one trimmed,
/// non-empty `credential` string. Anything else is `Invalid bootstrap
/// payload.`; only a well-formed credential that fails the exchange is
/// `Invalid bootstrap credential.`.
fn read_bootstrap_credential(headers: &HeaderMap, body: &[u8]) -> Result<String, Response> {
    if auth_json_body_exceeds_limit(headers, body) {
        return Err(body_too_large_response());
    }
    let payload: Value = serde_json::from_slice(body)
        .map_err(|_| invalid_payload_response(INVALID_BOOTSTRAP_PAYLOAD_ERROR))?;
    if !payload.is_object() {
        return Err(invalid_payload_response(INVALID_BOOTSTRAP_PAYLOAD_ERROR));
    }
    let credential = payload
        .get("credential")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| invalid_payload_response(INVALID_BOOTSTRAP_PAYLOAD_ERROR))?;
    Ok(credential.to_string())
}

fn parse_auth_json_object(body: &[u8], message: &str) -> Result<Value, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err(invalid_payload_response(message)),
    }
}

fn trimmed_non_empty_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    let text = value.get(key)?.as_str()?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn mutation_origin_rejection(
    headers: &HeaderMap,
    session: &AuthenticatedSession,
) -> Option<Response> {
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(headers);
    let raw_origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if crate::native_ws::should_reject_auth_mutation_origin(
        raw_origin,
        &request_origin,
        cfg,
        session.credential_source,
    ) {
        Some(json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "Trusted request origin required."}),
        ))
    } else {
        None
    }
}

pub(crate) fn remote_authorization_unavailable_response() -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error": crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE}),
    )
}

/// Upstream `authenticateHttpRequest`: token verification followed by remote
/// session admission for every verified non-local session. `Ok(None)` leaves
/// unauthenticated behavior to the caller; `Err` carries the upstream 503.
pub(crate) fn authenticate_http(
    headers: &HeaderMap,
) -> Result<Option<AuthenticatedSession>, Response> {
    let Some(session) = authenticate(headers) else {
        return Ok(None);
    };
    if crate::remote_sessions::require_remote_session_admission(
        session.access_origin.as_deref(),
    )
    .is_err()
    {
        return Err(remote_authorization_unavailable_response());
    }
    Ok(Some(session))
}

fn unauthorized_request_response() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        json!({"error": "Unauthorized request."}),
    )
}

fn authentication_required_response() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        json!({"error": "Authentication required."}),
    )
}

fn authenticate_http_required(headers: &HeaderMap) -> Result<AuthenticatedSession, Response> {
    // Upstream distinguishes an absent credential (401 "Authentication required.")
    // from a presented but invalid/expired/revoked one (401 "Unauthorized request.").
    if extract_session_token(headers).is_none() {
        return Err(authentication_required_response());
    }
    match authenticate_http(headers) {
        Ok(Some(session)) => Ok(session),
        Ok(None) => Err(unauthorized_request_response()),
        Err(response) => Err(response),
    }
}

/// Upstream `authenticateWebSocketUpgrade`: a non-blank `wsToken` query
/// credential is exclusive and never falls back to cookie/bearer credentials;
/// a blank or absent one falls back to ordinary HTTP session authentication.
pub(crate) fn authenticate_websocket_upgrade(
    headers: &HeaderMap,
    ws_token: Option<&str>,
) -> Result<AuthenticatedSession, Response> {
    if let Some(token) = ws_token.filter(|token| !token.trim().is_empty()) {
        let Some(session) = authenticate_websocket_ticket(token) else {
            return Err(unauthorized_request_response());
        };
        if crate::remote_sessions::require_remote_session_admission(
            session.access_origin.as_deref(),
        )
        .is_err()
        {
            return Err(remote_authorization_unavailable_response());
        }
        return Ok(session);
    }
    authenticate_http_required(headers)
}

fn create_session_row(
    subject: &str,
    role: &str,
    method: &str,
    label: Option<&str>,
    user_agent: Option<&str>,
    access_origin: Option<&str>,
) -> Option<(String, String)> {
    let conn = open_state_rw().ok()?;
    let session_id = uuid_v4();
    let now = now_iso();
    let expires = iso_plus_ms(auth_sessions::SESSION_TTL_MS);
    conn.execute(
        "INSERT INTO auth_sessions (session_id, subject, role, method, client_label, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![session_id, subject, role, method, label, user_agent, now, expires, access_origin],
    )
    .ok()?;
    let token = auth_sessions::issue_session_token(&session_id, subject, role, method)?;
    Some((session_id, token))
}

pub(crate) struct IssuedRemoteLease {
    pub(crate) session_id: String,
    pub(crate) token: String,
}

/// Issues a short-lived local bearer lease for a verified remote surface, the
/// Rust equivalent of upstream SessionCredentialService.issue({ accessOrigin:
/// "remote" }). Lease lifetime is capped by the caller's credential expiry.
pub(crate) fn issue_remote_lease(
    subject: &str,
    ttl_ms: u64,
    label: &str,
) -> Option<IssuedRemoteLease> {
    let session_id = uuid_v4();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let token = auth_sessions::issue_session_token_with_expiry(
        &session_id,
        subject,
        "client",
        "bearer-session-token",
        now_ms.saturating_add(ttl_ms),
    )?;
    let conn = open_state_rw().ok()?;
    let now = now_iso();
    let expires = iso_plus_ms(ttl_ms);
    conn.execute(
        "INSERT INTO auth_sessions (session_id, subject, role, method, client_label, issued_at, expires_at, access_origin) VALUES (?1,?2,'client','bearer-session-token',?3,?4,?5,'remote')",
        params![session_id, subject, label, now, expires],
    )
    .ok()?;
    Some(IssuedRemoteLease { session_id, token })
}

/// Revokes a server-issued lease and interrupts any live socket holding it.
pub(crate) fn revoke_remote_lease(session_id: &str) {
    if let Ok(conn) = open_state_rw() {
        let _ = conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id = ?1 AND revoked_at IS NULL",
            params![session_id, now_iso()],
        );
    }
    let ids = vec![session_id.to_string()];
    auth_sessions::clear_websocket_tickets(&ids);
    crate::auth_connections::interrupt_sessions(&ids);
}

/// Seeds the one-time bootstrap pairing credential for the local shell into
/// the secrets dir — exact upstream alphabet/length. Rotated on every boot so
/// the file always matches the one active bootstrap row.
pub fn seed_bootstrap_credential() {
    let Ok(conn) = open_state_rw() else { return };
    let now = now_iso();
    // The shell reads exactly one credential from the secrets dir, so the
    // active bootstrap row must always be the one in that file. Skipping the
    // reseed whenever an unrelated pairing link was active (a browser pairing
    // in progress) stranded the desktop shell after the next consume: the
    // file still held the old, already-consumed credential and every
    // reconnect failed with 401. Rotate the bootstrap rows every boot.
    let _ = conn.execute(
        "UPDATE auth_pairing_links SET revoked_at = ?1 WHERE method = 'browser-session-cookie' AND subject = 'bootstrap' AND revoked_at IS NULL",
        params![now],
    );
    let credential = generate_pairing_token();
    let expires = iso_plus_ms(24 * 60 * 60 * 1000);
    let _ = conn.execute(
        "INSERT INTO auth_pairing_links (id, credential, method, role, subject, label, created_at, expires_at, access_origin) VALUES (?1,?2,'browser-session-cookie','owner','bootstrap','Bootstrap',?3,?4,'local')",
        params![uuid_v4(), credential, now, expires],
    );
    let _ = crate::server_secrets::put_secret("bootstrap-credential", credential.as_bytes());
}

pub async fn bootstrap(headers: HeaderMap, body: Bytes) -> Response {
    let credential = match read_bootstrap_credential(&headers, &body) {
        Ok(credential) => credential,
        Err(response) => return response,
    };
    let access = startup_access();
    let Ok(conn) = open_state_rw() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "auth store unavailable"}),
        );
    };
    let now = now_iso();
    let trusted_local =
        access.desktop_mode && access.is_trusted_local_server_token(Some(credential.as_str()));
    let link: Option<(String, String, String, String, Option<String>)> = if trusted_local {
        None
    } else {
        conn.query_row(
            "SELECT id, role, subject, method, access_origin FROM auth_pairing_links WHERE credential = ?1 AND revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?2",
            params![credential, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok()
    };
    let (link_id, role, subject, method, access_origin) = if trusted_local {
        (
            None,
            "owner".to_string(),
            "desktop-bootstrap".to_string(),
            "browser-session-cookie".to_string(),
            Some("local".to_string()),
        )
    } else {
        let Some((link_id, role, subject, method, access_origin)) = link else {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({"error": "Invalid bootstrap credential."}),
            );
        };
        (Some(link_id), role, subject, method, access_origin)
    };
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let Some((_session_id, token)) = create_session_row(
        &subject,
        &role,
        &method,
        None,
        ua.as_deref(),
        access_origin.as_deref(),
    ) else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "failed to create session"}),
        );
    };
    // One-time semantics: the credential is consumed exactly once.
    if let Some(link_id) = link_id.as_deref() {
        let _ = conn.execute(
            "UPDATE auth_pairing_links SET consumed_at = ?2 WHERE id = ?1",
            params![link_id, now],
        );
    }
    // The desktop shell re-bootstraps whenever its persisted session expires
    // while a managed backend outlives it. Rotating a fresh credential into
    // the secrets file after every consume keeps that file usable for the
    // next shell launch instead of stranding it on the consumed one.
    drop(conn);
    if link_id.is_some() {
        seed_bootstrap_credential();
    }
    let expires_at = iso_plus_ms(auth_sessions::SESSION_TTL_MS);
    let mut cookie = format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Expires={}",
        access.session_cookie_name(),
        token,
        expires_at
    );
    if access.cookie_secure() {
        cookie.push_str("; Secure");
    }
    (
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::SET_COOKIE, cookie),
        ],
        axum::Json(json!({
            "authenticated": true,
            "role": role,
            "sessionMethod": method,
            "expiresAt": expires_at,
        })),
    )
        .into_response()
}

/// Upstream `ServerAuth.getSessionState`: identity introspection returns the
/// same descriptor for both branches, omits subject, includes the token's
/// claim expiry, and never applies remote admission (a refused remote lease
/// is still an authenticated identity, not a sign-out).
pub async fn session_state(headers: HeaderMap) -> Response {
    match authenticate(&headers) {
        Some(session) => {
            let mut body = json!({
                "authenticated": true,
                "auth": auth_descriptor(),
                "role": session.role,
                "sessionMethod": session.method,
            });
            if let Some(expires_at) = session.expires_at {
                body["expiresAt"] = json!(expires_at);
            }
            json_response(StatusCode::OK, body)
        }
        None => json_response(
            StatusCode::OK,
            json!({
                "authenticated": false,
                "auth": auth_descriptor(),
            }),
        ),
    }
}

fn iso_millis(text: &str) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .and_then(|value| u64::try_from(value.timestamp_millis()).ok())
}

fn iso_from_millis(ms: u64) -> String {
    // Upstream serializes `DateTime.Utc` with millisecond precision, matching
    // the ticket's `exp` claim exactly.
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(i64::try_from(ms).unwrap_or(i64::MAX))
        .map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| crate::projects_fileops::iso8601(ms / 1000))
}

fn websocket_token_issue_failure() -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "Failed to issue websocket token."}),
    )
}

pub async fn ws_token(headers: HeaderMap) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = mutation_origin_rejection(&headers, &session) {
        return response;
    }
    // Upstream `issueWebSocketToken` re-reads the durable row and refuses to
    // mint a ticket once the session is gone, revoked, or expired.
    let session_row: Option<(Option<String>, String)> = open_state_rw()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT revoked_at, expires_at FROM auth_sessions WHERE session_id = ?1",
                params![session.session_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
            )
            .ok()
        });
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let session_expires_at_ms = match session_row {
        Some((Some(_), _)) => return websocket_token_issue_failure(),
        Some((None, expires_at)) => match iso_millis(&expires_at) {
            Some(expires_ms) if expires_ms > now_ms => expires_ms,
            _ => return websocket_token_issue_failure(),
        },
        None => return websocket_token_issue_failure(),
    };
    let (token, expires_at_ms) =
        match auth_sessions::issue_websocket_ticket(&session.session_id, session_expires_at_ms) {
            Ok(issued) => issued,
            Err(auth_sessions::WebSocketTicketIssueError::Capacity { .. }) => {
                return json_response(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({"error": "Outstanding websocket ticket capacity exceeded."}),
                );
            }
            Err(auth_sessions::WebSocketTicketIssueError::SigningUnavailable) => {
                return websocket_token_issue_failure();
            }
        };
    json_response(
        StatusCode::OK,
        json!({
            "token": token,
            "expiresAt": iso_from_millis(expires_at_ms),
        }),
    )
}

pub async fn pairing_token(headers: HeaderMap, body: Bytes) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = mutation_origin_rejection(&headers, &session) {
        return response;
    }
    if session.role != "owner" {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "Only owner sessions can create pairing credentials."}),
        );
    }
    if auth_json_body_exceeds_limit(&headers, &body) {
        return body_too_large_response();
    }
    let label: Option<String> = if body.is_empty() {
        None
    } else {
        let payload = match parse_auth_json_object(&body, INVALID_PAIRING_CREDENTIAL_PAYLOAD_ERROR)
        {
            Ok(value) => value,
            Err(response) => return response,
        };
        match payload.get("label") {
            None => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return invalid_payload_response(INVALID_PAIRING_CREDENTIAL_PAYLOAD_ERROR);
                }
                Some(trimmed.to_string())
            }
            Some(_) => {
                return invalid_payload_response(INVALID_PAIRING_CREDENTIAL_PAYLOAD_ERROR);
            }
        }
    };
    let credential = generate_pairing_token();
    let id = uuid_v4();
    let now = now_iso();
    let expires = iso_plus_ms(5 * 60 * 1000);
    let Ok(conn) = open_state_rw() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "auth store unavailable"}),
        );
    };
    let inserted = conn.execute(
        "INSERT INTO auth_pairing_links (id, credential, method, role, subject, label, created_at, expires_at, access_origin) VALUES (?1,?2,'browser-session-cookie','client','one-time-token',?3,?4,?5,'remote')",
        params![id, credential, label.as_deref(), now, expires],
    );
    if inserted.is_err() {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "failed to create pairing credential"}),
        );
    }
    let mut response_body = json!({
        "id": id,
        "credential": credential,
        "expiresAt": expires,
    });
    if let Some(label) = label {
        response_body["label"] = json!(label);
    }
    json_response(StatusCode::OK, response_body)
}

pub async fn logout(headers: HeaderMap) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = mutation_origin_rejection(&headers, &session) {
        return response;
    }
    let revoked = match open_state_rw() {
        Ok(conn) => match conn.execute(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id = ?1 AND revoked_at IS NULL",
            params![session.session_id, now_iso()],
        ) {
            Ok(rows) => rows > 0,
            Err(_) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": "Failed to log out authenticated session."}),
                );
            }
        },
        Err(_) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "Failed to log out authenticated session."}),
            );
        }
    };
    if revoked {
        crate::auth_sessions::clear_websocket_tickets(&[session.session_id.clone()]);
        crate::auth_connections::interrupt_sessions(&[session.session_id]);
    }
    let access = startup_access();
    let mut cookie = format!(
        "{}=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Path=/; SameSite=Lax",
        access.session_cookie_name()
    );
    if access.cookie_secure() {
        cookie.push_str("; Secure");
    }
    (
        StatusCode::OK,
        [(header::SET_COOKIE, cookie)],
        axum::Json(json!({ "revoked": revoked })),
    )
        .into_response()
}

pub async fn clients(headers: HeaderMap) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = owner_manage_network_access_rejection(&session) {
        return response;
    }
    let Ok(conn) = open_state_rw() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "auth store unavailable"}),
        );
    };
    let now = now_iso();
    let mut stmt = match conn.prepare(
        "SELECT session_id, subject, role, method, client_label, client_ip_address, client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at, last_connected_at FROM auth_sessions WHERE revoked_at IS NULL AND expires_at > ?1 ORDER BY issued_at DESC, session_id DESC",
    ) {
        Ok(s) => s,
        Err(_) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "query failed"})),
    };
    let mut rows: Vec<Value> = stmt
        .query_map(params![now], |r| {
            let session_id: String = r.get(0)?;
            let mut client = serde_json::Map::new();
            if let Some(label) = r.get::<_, Option<String>>(4)? {
                client.insert("label".into(), json!(label));
            }
            if let Some(ip_address) = r.get::<_, Option<String>>(5)? {
                client.insert("ipAddress".into(), json!(ip_address));
            }
            if let Some(user_agent) = r.get::<_, Option<String>>(6)? {
                client.insert("userAgent".into(), json!(user_agent));
            }
            let device_type = r
                .get::<_, Option<String>>(7)?
                .unwrap_or_else(|| "unknown".to_string());
            client.insert("deviceType".into(), json!(device_type));
            if let Some(os) = r.get::<_, Option<String>>(8)? {
                client.insert("os".into(), json!(os));
            }
            if let Some(browser) = r.get::<_, Option<String>>(9)? {
                client.insert("browser".into(), json!(browser));
            }
            let connected = crate::auth_connections::is_session_connected(&session_id);
            let current = session_id == session.session_id;
            Ok(json!({
                "sessionId": session_id,
                "subject": r.get::<_, String>(1)?,
                "role": r.get::<_, String>(2)?,
                "method": r.get::<_, String>(3)?,
                "client": Value::Object(client),
                "issuedAt": r.get::<_, String>(10)?,
                "expiresAt": r.get::<_, String>(11)?,
                "lastConnectedAt": r.get::<_, Option<String>>(12)?,
                "connected": connected,
                "current": current,
            }))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    // Upstream listSessions ordering: owner first, connected first, newest issued.
    rows.sort_by(|left, right| {
        let priority = |row: &Value| {
            let owner = row.get("role").and_then(Value::as_str) == Some("owner");
            let connected = row.get("connected").and_then(Value::as_bool).unwrap_or(false);
            (!owner, !connected)
        };
        priority(left).cmp(&priority(right))
    });
    json_response(StatusCode::OK, json!({ "clients": rows }))
}

pub async fn clients_revoke(headers: HeaderMap, body: Bytes) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = mutation_origin_rejection(&headers, &session) {
        return response;
    }
    if let Some(response) = owner_manage_network_access_rejection(&session) {
        return response;
    }
    if auth_json_body_exceeds_limit(&headers, &body) {
        return body_too_large_response();
    }
    let payload = match parse_auth_json_object(&body, INVALID_REVOKE_CLIENT_PAYLOAD_ERROR) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(target) = trimmed_non_empty_field(&payload, "sessionId") else {
        return invalid_payload_response(INVALID_REVOKE_CLIENT_PAYLOAD_ERROR);
    };
    if target == session.session_id.as_str() {
        return json_response(
            StatusCode::FORBIDDEN,
            json!({"error": "Use revoke other clients to keep the current owner session active."}),
        );
    }
    let revoked = match open_state_rw() {
        Ok(conn) => conn
            .execute(
                "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id = ?1 AND revoked_at IS NULL",
                params![target, now_iso()],
            )
            .map(|rows| rows > 0)
            .unwrap_or(false),
        Err(_) => false,
    };
    if revoked {
        crate::auth_sessions::clear_websocket_tickets(&[target.to_string()]);
        crate::auth_connections::interrupt_sessions(&[target.to_string()]);
    }
    json_response(StatusCode::OK, json!({ "revoked": revoked }))
}

/// Bearer bootstrap variant: same exchange, but the session token travels in
/// the JSON body instead of a cookie — for non-browser clients.
pub async fn bootstrap_bearer(headers: HeaderMap, body: Bytes) -> Response {
    let credential = match read_bootstrap_credential(&headers, &body) {
        Ok(credential) => credential,
        Err(response) => return response,
    };
    let access = startup_access();
    let Ok(conn) = open_state_rw() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "auth store unavailable"}),
        );
    };
    let now = now_iso();
    let trusted_local =
        access.desktop_mode && access.is_trusted_local_server_token(Some(credential.as_str()));
    let link: Option<(String, String, String, String, Option<String>)> = if trusted_local {
        None
    } else {
        conn.query_row(
            "SELECT id, role, subject, method, access_origin FROM auth_pairing_links WHERE credential = ?1 AND revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?2",
            params![credential, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok()
    };
    let (link_id, role, subject, access_origin) = if trusted_local {
        (
            None,
            "owner".to_string(),
            "desktop-bootstrap".to_string(),
            Some("local".to_string()),
        )
    } else {
        let Some((link_id, role, subject, _method, access_origin)) = link else {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({"error": "Invalid bootstrap credential."}),
            );
        };
        (Some(link_id), role, subject, access_origin)
    };
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let Some((_session_id, token)) = create_session_row(
        &subject,
        &role,
        "bearer-session-token",
        None,
        ua.as_deref(),
        access_origin.as_deref(),
    ) else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "failed to create session"}),
        );
    };
    if let Some(link_id) = link_id.as_deref() {
        let _ = conn.execute(
            "UPDATE auth_pairing_links SET consumed_at = ?2 WHERE id = ?1",
            params![link_id, now],
        );
    }
    drop(conn);
    if link_id.is_some() {
        seed_bootstrap_credential();
    }
    json_response(
        StatusCode::OK,
        json!({
            "authenticated": true,
            "role": role,
            "sessionMethod": "bearer-session-token",
            "expiresAt": iso_plus_ms(auth_sessions::SESSION_TTL_MS),
            "sessionToken": token,
        }),
    )
}

pub async fn pairing_links(headers: HeaderMap) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = owner_manage_network_access_rejection(&session) {
        return response;
    }
    let Ok(conn) = open_state_rw() else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "auth store unavailable"}),
        );
    };
    let now = now_iso();
    let mut stmt = match conn.prepare(
        "SELECT id, credential, role, subject, label, created_at, expires_at FROM auth_pairing_links WHERE purpose = 'local-session' AND revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?1 AND role = 'client' AND subject <> 'owner-bootstrap' ORDER BY created_at DESC, id DESC",
    ) {
        Ok(s) => s,
        Err(_) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "query failed"})),
    };
    let rows: Vec<Value> = stmt
        .query_map(params![now], |r| {
            let mut link = serde_json::Map::new();
            link.insert("id".into(), json!(r.get::<_, String>(0)?));
            link.insert("credential".into(), json!(r.get::<_, String>(1)?));
            link.insert("role".into(), json!(r.get::<_, String>(2)?));
            link.insert("subject".into(), json!(r.get::<_, String>(3)?));
            if let Some(label) = r.get::<_, Option<String>>(4)? {
                link.insert("label".into(), json!(label));
            }
            link.insert("createdAt".into(), json!(r.get::<_, String>(5)?));
            link.insert("expiresAt".into(), json!(r.get::<_, String>(6)?));
            Ok(Value::Object(link))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default();
    json_response(StatusCode::OK, json!({ "links": rows }))
}

pub async fn pairing_links_revoke(headers: HeaderMap, body: Bytes) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = mutation_origin_rejection(&headers, &session) {
        return response;
    }
    if let Some(response) = owner_manage_network_access_rejection(&session) {
        return response;
    }
    if auth_json_body_exceeds_limit(&headers, &body) {
        return body_too_large_response();
    }
    let payload = match parse_auth_json_object(&body, INVALID_REVOKE_PAIRING_LINK_PAYLOAD_ERROR) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(target) = trimmed_non_empty_field(&payload, "id") else {
        return invalid_payload_response(INVALID_REVOKE_PAIRING_LINK_PAYLOAD_ERROR);
    };
    let revoked = match open_state_rw() {
        Ok(conn) => conn
            .execute(
                "UPDATE auth_pairing_links SET revoked_at = ?2 WHERE id = ?1 AND purpose = 'local-session' AND revoked_at IS NULL AND consumed_at IS NULL",
                params![target, now_iso()],
            )
            .map(|rows| rows > 0)
            .unwrap_or(false),
        Err(_) => false,
    };
    json_response(StatusCode::OK, json!({ "revoked": revoked }))
}

pub async fn clients_revoke_others(headers: HeaderMap) -> Response {
    let session = match authenticate_http_required(&headers) {
        Ok(session) => session,
        Err(response) => return response,
    };
    if let Some(response) = mutation_origin_rejection(&headers, &session) {
        return response;
    }
    if let Some(response) = owner_manage_network_access_rejection(&session) {
        return response;
    }
    let revoke_others_failure = || {
        json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "Failed to revoke other client sessions."}),
        )
    };
    let Ok(conn) = open_state_rw() else {
        return revoke_others_failure();
    };
    // Single UPDATE ... RETURNING matches upstream `revokeAllExcept` and keeps
    // the returned IDs exactly the rows this call revoked.
    let revoked_ids: Vec<String> = match conn
        .prepare(
            "UPDATE auth_sessions SET revoked_at = ?2 WHERE session_id <> ?1 AND revoked_at IS NULL RETURNING session_id",
        )
        .and_then(|mut statement| {
            let rows = statement.query_map(
                params![session.session_id, now_iso()],
                |row| row.get::<_, String>(0),
            )?;
            rows.collect::<Result<Vec<_>, _>>()
        }) {
        Ok(ids) => ids,
        Err(_) => return revoke_others_failure(),
    };
    if !revoked_ids.is_empty() {
        crate::auth_sessions::clear_websocket_tickets(&revoked_ids);
        crate::auth_connections::interrupt_sessions(&revoked_ids);
    }
    let revoked_count = revoked_ids.len();
    json_response(StatusCode::OK, json!({ "revokedCount": revoked_count }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, header};

    struct HomeGuard {
        previous: Option<String>,
        dir: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "{prefix}-{}",
                crate::orchestration_engine::uuid_v4()
            ));
            std::fs::create_dir_all(dir.join("userdata")).unwrap();
            let previous = std::env::var("SYNARA_HOME").ok();
            unsafe {
                std::env::set_var("SYNARA_HOME", &dir);
            }
            let conn = open_state_rw().unwrap();
            crate::migrations::run_pending(&conn).unwrap();
            Self { previous, dir }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => unsafe { std::env::set_var("SYNARA_HOME", value) },
                None => unsafe { std::env::remove_var("SYNARA_HOME") },
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        headers
    }

    const STARTUP_ENV_KEYS: [&str; 6] = [
        "SYNARA_MODE",
        "SYNARA_HOST",
        "PORT",
        "SYNARA_AUTH_TOKEN",
        "SYNARA_PUBLIC_URL",
        "SYNARA_SSH_FORWARD_PORT",
    ];

    struct StartupEnvGuard {
        previous: Vec<(&'static str, Option<String>)>,
    }

    impl StartupEnvGuard {
        fn new() -> Self {
            Self {
                previous: STARTUP_ENV_KEYS
                    .iter()
                    .map(|key| (*key, std::env::var(key).ok()))
                    .collect(),
            }
        }

        fn set(&self, key: &'static str, value: &str) {
            unsafe {
                std::env::set_var(key, value);
            }
        }

        fn remove(&self, key: &'static str) {
            unsafe {
                std::env::remove_var(key);
            }
        }

        fn clear_all(&self) {
            for key in STARTUP_ENV_KEYS {
                self.remove(key);
            }
        }
    }

    impl Drop for StartupEnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.previous.drain(..) {
                match value {
                    Some(value) => unsafe { std::env::set_var(key, value) },
                    None => unsafe { std::env::remove_var(key) },
                }
            }
        }
    }

    fn cookie_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            format!("{}={token}", session_cookie_name()).parse().unwrap(),
        );
        headers
    }

    #[tokio::test]
    async fn remote_leases_and_pairing_keep_remote_access_origin_while_bootstrap_is_local() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-origin");

        let lease = issue_remote_lease("remote-user", 60_000, "Remote lease").expect("lease");
        let conn = open_state_rw().unwrap();
        let origin: Option<String> = conn
            .query_row(
                "SELECT access_origin FROM auth_sessions WHERE session_id = ?1",
                params![lease.session_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin.as_deref(), Some("remote"));
        let bearer = authenticate(&bearer_headers(&lease.token)).expect("bearer auth");
        assert_eq!(bearer.session_id, lease.session_id);
        assert_eq!(bearer.access_origin.as_deref(), Some("remote"));
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (ticket, _) =
            auth_sessions::issue_websocket_ticket(&lease.session_id, now_ms + 60_000).unwrap();
        let ticketed = authenticate_websocket_ticket(&ticket).expect("ticket auth");
        assert_eq!(ticketed.access_origin.as_deref(), Some("remote"));
        drop(conn);

        seed_bootstrap_credential();
        let credential = String::from_utf8(
            crate::server_secrets::get_secret("bootstrap-credential").unwrap(),
        )
        .unwrap();
        let conn = open_state_rw().unwrap();
        let origin: Option<String> = conn
            .query_row(
                "SELECT access_origin FROM auth_pairing_links WHERE credential = ?1",
                params![credential],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin.as_deref(), Some("local"));
        drop(conn);
        let response = bootstrap(
            HeaderMap::new(),
            Bytes::from(json!({ "credential": credential }).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let set_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let token = set_cookie
            .split(';')
            .next()
            .unwrap()
            .split_once('=')
            .unwrap()
            .1
            .to_string();
        let mut cookie_headers = HeaderMap::new();
        cookie_headers.insert(
            header::COOKIE,
            format!("{}={token}", session_cookie_name()).parse().unwrap(),
        );
        let local_session = authenticate(&cookie_headers).expect("local auth");
        assert_eq!(local_session.access_origin.as_deref(), Some("local"));
        cookie_headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        cookie_headers.insert(
            header::ORIGIN,
            "http://127.0.0.1:8080".parse().unwrap(),
        );

        let response = pairing_token(
            cookie_headers,
            Bytes::from(json!({ "role": "client" }).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let pairing_credential = serde_json::from_slice::<Value>(&body).unwrap()["credential"]
            .as_str()
            .unwrap()
            .to_string();
        let conn = open_state_rw().unwrap();
        let origin: Option<String> = conn
            .query_row(
                "SELECT access_origin FROM auth_pairing_links WHERE credential = ?1",
                params![pairing_credential],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin.as_deref(), Some("remote"));
        drop(conn);
        let response = bootstrap_bearer(
            HeaderMap::new(),
            Bytes::from(json!({ "credential": pairing_credential }).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let session_token = serde_json::from_slice::<Value>(&body).unwrap()["sessionToken"]
            .as_str()
            .unwrap()
            .to_string();
        let paired = authenticate(&bearer_headers(&session_token)).expect("paired auth");
        assert_eq!(paired.access_origin.as_deref(), Some("remote"));
    }

    #[tokio::test]
    async fn http_authentication_requires_remote_admission_for_non_local_sessions() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-http-admission");
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);

        let lease = issue_remote_lease("remote-user", 60_000, "Remote lease").expect("lease");
        let (local_token, unknown_token) = {
            let conn = open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'local-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
                params!["local-http-session"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'unknown-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z',NULL)",
                params!["unknown-http-session"],
            )
            .unwrap();
            drop(conn);
            let local_token = auth_sessions::issue_session_token(
                "local-http-session",
                "local-user",
                "owner",
                "browser-session-cookie",
            )
            .expect("local token");
            let unknown_token = auth_sessions::issue_session_token(
                "unknown-http-session",
                "unknown-user",
                "owner",
                "browser-session-cookie",
            )
            .expect("unknown token");
            (local_token, unknown_token)
        };

        for token in [&lease.token, &unknown_token] {
            let response = clients(bearer_headers(token)).await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                parsed["error"],
                crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE
            );
        }

        let response = session_state(bearer_headers(&lease.token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["authenticated"], true);

        let response = clients(bearer_headers(&local_token)).await;
        assert_eq!(response.status(), StatusCode::OK);

        let response = clients(HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], "Authentication required.");

        let release_guard = crate::remote_sessions::register_admission_guard(
            crate::remote_sessions::AdmissionGuard::new("https://account.example", || true),
        );
        // Admission now passes for both; the client-role lease is then rejected
        // by the owner-only clients gate, while the owner session lists normally.
        let admitted_lease = clients(bearer_headers(&lease.token)).await;
        assert_eq!(admitted_lease.status(), StatusCode::FORBIDDEN);
        let admitted_owner = clients(bearer_headers(&unknown_token)).await;
        assert_eq!(admitted_owner.status(), StatusCode::OK);
        drop(release_guard);
    }

    #[tokio::test]
    async fn http_session_credential_source_matches_bearer_and_cookie_precedence() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-credential-source");
        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'credential-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
            params!["credential-source-session"],
        )
        .unwrap();
        drop(conn);
        let token = auth_sessions::issue_session_token(
            "credential-source-session",
            "credential-user",
            "owner",
            "browser-session-cookie",
        )
        .expect("token");

        let bearer = authenticate(&bearer_headers(&token)).expect("bearer auth");
        assert_eq!(bearer.credential_source, CredentialSource::Bearer);
        let cookie = authenticate(&cookie_headers(&token)).expect("cookie auth");
        assert_eq!(cookie.credential_source, CredentialSource::Cookie);

        let mut both = cookie_headers(&token);
        both.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(
            authenticate(&both).expect("preferred bearer").credential_source,
            CredentialSource::Bearer
        );
        let mut empty_bearer = cookie_headers(&token);
        empty_bearer.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(
            authenticate(&empty_bearer)
                .expect("cookie fallback")
                .credential_source,
            CredentialSource::Cookie
        );
    }

    #[tokio::test]
    async fn auth_mutations_require_trusted_origin_for_cookie_sessions_only() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-mutation-origin");
        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'origin-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
            params!["mutation-origin-session"],
        )
        .unwrap();
        drop(conn);
        let token = auth_sessions::issue_session_token(
            "mutation-origin-session",
            "origin-user",
            "owner",
            "browser-session-cookie",
        )
        .expect("token");
        let body = Bytes::from(json!({"id": "missing"}).to_string());

        for response in [
            ws_token(cookie_headers(&token)).await,
            pairing_token(cookie_headers(&token), body.clone()).await,
            logout(cookie_headers(&token)).await,
            clients_revoke(
                cookie_headers(&token),
                Bytes::from(json!({"sessionId": "other"}).to_string()),
            )
            .await,
            pairing_links_revoke(cookie_headers(&token), body.clone()).await,
            clients_revoke_others(cookie_headers(&token)).await,
        ] {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let parsed: Value = serde_json::from_slice(&response_body).unwrap();
            assert_eq!(parsed["error"], "Trusted request origin required.");
        }

        let bearer_response = pairing_links_revoke(bearer_headers(&token), body.clone()).await;
        assert_eq!(bearer_response.status(), StatusCode::OK);

        let mut trusted_cookie = cookie_headers(&token);
        trusted_cookie.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        trusted_cookie.insert(
            header::ORIGIN,
            "http://127.0.0.1:8080".parse().unwrap(),
        );
        let trusted_response = pairing_links_revoke(trusted_cookie, body.clone()).await;
        assert_eq!(trusted_response.status(), StatusCode::OK);

        for raw_origin in ["https://evil.example", "null", "not a url"] {
            for credential in [CredentialSource::Cookie, CredentialSource::Bearer] {
                let mut headers = match credential {
                    CredentialSource::Cookie => cookie_headers(&token),
                    CredentialSource::Bearer => bearer_headers(&token),
                };
                headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
                headers.insert(header::ORIGIN, raw_origin.parse().unwrap());
                let response = pairing_links_revoke(headers, body.clone()).await;
                assert_eq!(
                    response.status(),
                    StatusCode::FORBIDDEN,
                    "{raw_origin} must reject {credential:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn auth_mutation_remote_admission_precedes_origin_rejection() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-mutation-admission");
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);

        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'remote-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','remote')",
            params!["remote-mutation-session"],
        )
        .unwrap();
        drop(conn);
        let token = auth_sessions::issue_session_token(
            "remote-mutation-session",
            "remote-user",
            "owner",
            "browser-session-cookie",
        )
        .expect("token");
        let body = Bytes::from(json!({"id": "missing"}).to_string());

        let response = pairing_links_revoke(cookie_headers(&token), body).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let response_body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: Value = serde_json::from_slice(&response_body).unwrap();
        assert_eq!(
            parsed["error"],
            crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE
        );

        let mut identity_headers = cookie_headers(&token);
        identity_headers.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        let identity = session_state(identity_headers).await;
        assert_eq!(identity.status(), StatusCode::OK);
    }

    fn seed_session(
        session_id: &str,
        subject: &str,
        role: &str,
        method: &str,
        access_origin: &str,
    ) -> String {
        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO auth_sessions (session_id, subject, role, method, client_label, client_ip_address, client_user_agent, client_device_type, client_os, client_browser, issued_at, expires_at, access_origin) VALUES (?1,?2,?3,?4,'Laptop','10.0.0.2','Test UA','desktop','Windows','Chrome','2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z',?5)",
            params![session_id, subject, role, method, access_origin],
        )
        .unwrap();
        drop(conn);
        auth_sessions::issue_session_token(session_id, subject, role, method).expect("token")
    }

    async fn response_json(response: Response) -> Value {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn logout_requires_authentication_and_revokes_exact_session() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-logout");

        let unauthenticated = logout(HeaderMap::new()).await;
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(unauthenticated).await["error"],
            "Authentication required."
        );

        let token = seed_session(
            "logout-session",
            "logout-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        let response = logout(bearer_headers(&token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.contains(&format!("{}=;", session_cookie_name())));
        assert!(cookie.contains("Expires=Thu, 01 Jan 1970 00:00:00 GMT"));
        assert!(cookie.contains("Max-Age=0"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("Path=/"));
        assert!(cookie.contains("SameSite=Lax"));
        assert_eq!(response_json(response).await, json!({ "revoked": true }));

        let state = response_json(session_state(cookie_headers(&token)).await).await;
        assert_eq!(state["authenticated"], false);

        // A revoked session token is a presented-but-invalid credential.
        let second = logout(bearer_headers(&token)).await;
        assert_eq!(second.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(second).await,
            json!({ "error": "Unauthorized request." })
        );
    }

    #[tokio::test]
    async fn authenticated_mutations_distinguish_missing_and_invalid_credentials() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-mutation-auth-errors");
        let invalid = bearer_headers("not-a-valid-token");

        for response in [
            ws_token(HeaderMap::new()).await,
            logout(HeaderMap::new()).await,
            clients_revoke_others(HeaderMap::new()).await,
        ] {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response_json(response).await,
                json!({ "error": "Authentication required." })
            );
        }
        for response in [
            ws_token(invalid.clone()).await,
            logout(invalid.clone()).await,
            clients_revoke_others(invalid.clone()).await,
        ] {
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response_json(response).await,
                json!({ "error": "Unauthorized request." })
            );
        }
    }

    #[tokio::test]
    async fn ws_token_response_shape_and_expiry_precision_match_upstream() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-ws-token-shape");
        let token = seed_session(
            "ws-token-shape",
            "ws-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        let response = ws_token(bearer_headers(&token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body.as_object().unwrap().len(), 2);
        let expires_at = body["expiresAt"].as_str().expect("expiresAt");
        // DateTime.Utc serializes with millisecond precision.
        assert_eq!(expires_at.len(), 24, "{expires_at}");
        assert!(expires_at.ends_with('Z'));
        assert_eq!(&expires_at[19..20], ".");
        let ticket = body["token"].as_str().expect("token");
        let (payload, _) = ticket.split_once('.').expect("two-part ticket");
        let claims: Value =
            serde_json::from_slice(&auth_sessions::base64url_decode(payload).unwrap()).unwrap();
        assert_eq!(
            claims["exp"].as_u64().unwrap(),
            iso_millis(expires_at).unwrap(),
            "response expiresAt must match ticket exp claim"
        );

        // The ticket expiry is capped by the session's own expiry.
        let session_expires = iso_plus_ms(60_000);
        {
            let conn = open_state_rw().unwrap();
            conn.execute(
                "UPDATE auth_sessions SET expires_at = ?2 WHERE session_id = ?1",
                params!["ws-token-shape", session_expires],
            )
            .unwrap();
        }
        let response = ws_token(bearer_headers(&token)).await;
        let status = response.status();
        let body = response_json(response).await;
        assert_eq!(status, StatusCode::OK, "body={body} session_expires={session_expires}");
        let expires_at = body["expiresAt"].as_str().expect("expiresAt");
        assert!(
            iso_millis(expires_at).unwrap() <= iso_millis(&session_expires).unwrap(),
            "ticket expiry {expires_at} must not outlive session {session_expires}"
        );
    }

    #[tokio::test]
    async fn ws_token_capacity_error_uses_exact_upstream_shape() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-ws-token-capacity");
        let token = seed_session(
            "ws-token-capacity",
            "capacity-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        let limit = auth_sessions::MAX_OUTSTANDING_WEBSOCKET_TICKETS_PER_SESSION;
        for _ in 0..limit {
            let response = ws_token(bearer_headers(&token)).await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = ws_token(bearer_headers(&token)).await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Outstanding websocket ticket capacity exceeded." })
        );
    }

    #[tokio::test]
    async fn revoke_others_counts_expired_unrevoked_sessions_like_upstream() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-revoke-others-expired");
        let owner_token = seed_session(
            "revoke-owner",
            "owner-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        seed_session(
            "revoke-expired",
            "expired-user",
            "client",
            "browser-session-cookie",
            "local",
        );
        {
            let conn = open_state_rw().unwrap();
            conn.execute(
                "UPDATE auth_sessions SET expires_at = '2000-01-01T00:00:00.000Z' WHERE session_id = 'revoke-expired'",
                [],
            )
            .unwrap();
        }
        let response = clients_revoke_others(bearer_headers(&owner_token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await,
            json!({ "revokedCount": 1 })
        );
    }

    #[tokio::test]
    async fn owner_only_client_and_pairing_routes_reject_client_sessions() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-owner-only");
        let token = seed_session(
            "client-session",
            "client-user",
            "client",
            "bearer-session-token",
            "local",
        );

        for response in [
            clients(bearer_headers(&token)).await,
            pairing_links(bearer_headers(&token)).await,
            clients_revoke(
                bearer_headers(&token),
                Bytes::from(json!({"sessionId": "other"}).to_string()),
            )
            .await,
            clients_revoke_others(bearer_headers(&token)).await,
            pairing_links_revoke(
                bearer_headers(&token),
                Bytes::from(json!({"id": "other"}).to_string()),
            )
            .await,
        ] {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(
                response_json(response).await["error"],
                OWNER_MANAGE_NETWORK_ACCESS_ERROR
            );
        }

        let response = pairing_token(bearer_headers(&token), Bytes::from("{}")).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json(response).await["error"],
            "Only owner sessions can create pairing credentials."
        );
    }

    #[tokio::test]
    async fn revoke_client_and_revoke_others_match_upstream_results() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-revoke-client");
        let owner_token = seed_session(
            "owner-session",
            "owner-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        let other_token = seed_session(
            "other-session",
            "other-user",
            "client",
            "browser-session-cookie",
            "local",
        );

        for raw in [
            "{",
            "{}",
            r#"{"sessionId":"   "}"#,
            r#"{"sessionId":5}"#,
            r#"{"sessionId":null}"#,
        ] {
            let response =
                clients_revoke(bearer_headers(&owner_token), Bytes::from(raw)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw}");
            assert_eq!(
                response_json(response).await["error"],
                "Invalid revoke client payload."
            );
        }

        let self_revoke = clients_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"sessionId": "owner-session"}).to_string()),
        )
        .await;
        assert_eq!(self_revoke.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response_json(self_revoke).await["error"],
            "Use revoke other clients to keep the current owner session active."
        );

        let missing = clients_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"sessionId": "missing"}).to_string()),
        )
        .await;
        assert_eq!(missing.status(), StatusCode::OK);
        assert_eq!(response_json(missing).await, json!({ "revoked": false }));

        let revoked = clients_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"sessionId": "  other-session  "}).to_string()),
        )
        .await;
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(response_json(revoked).await, json!({ "revoked": true }));

        let other_state = response_json(session_state(cookie_headers(&other_token)).await).await;
        assert_eq!(other_state["authenticated"], false);

        let already = clients_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"sessionId": "other-session"}).to_string()),
        )
        .await;
        assert_eq!(
            response_json(already).await,
            json!({ "revoked": false })
        );

        seed_session(
            "extra-1",
            "extra-user",
            "client",
            "browser-session-cookie",
            "local",
        );
        seed_session(
            "extra-2",
            "extra-user",
            "client",
            "browser-session-cookie",
            "local",
        );
        let others = clients_revoke_others(bearer_headers(&owner_token)).await;
        assert_eq!(others.status(), StatusCode::OK);
        assert_eq!(
            response_json(others).await,
            json!({ "revokedCount": 2 })
        );
        let again = clients_revoke_others(bearer_headers(&owner_token)).await;
        assert_eq!(
            response_json(again).await,
            json!({ "revokedCount": 0 })
        );
    }

    #[tokio::test]
    async fn pairing_link_payload_validation_and_responses_match_upstream() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-pairing");
        let owner_token = seed_session(
            "pairing-owner",
            "owner-user",
            "owner",
            "bearer-session-token",
            "local",
        );

        for raw in ["{", "[]", r#"{"label":5}"#, r#"{"label":"   "}"#, r#"{"label":null}"#] {
            let response =
                pairing_token(bearer_headers(&owner_token), Bytes::from(raw)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw}");
            assert_eq!(
                response_json(response).await["error"],
                "Invalid pairing credential payload."
            );
        }

        let unlabeled = pairing_token(bearer_headers(&owner_token), Bytes::new()).await;
        assert_eq!(unlabeled.status(), StatusCode::OK);
        let unlabeled = response_json(unlabeled).await;
        assert!(unlabeled.get("label").is_none());
        assert!(unlabeled["credential"].as_str().is_some());
        let unlabeled_id = unlabeled["id"].as_str().unwrap().to_string();

        let labeled = pairing_token(
            bearer_headers(&owner_token),
            Bytes::from(json!({"label": "  Phone  "}).to_string()),
        )
        .await;
        assert_eq!(labeled.status(), StatusCode::OK);
        let labeled = response_json(labeled).await;
        assert_eq!(labeled["label"], "Phone");
        let labeled_id = labeled["id"].as_str().unwrap().to_string();

        let conn = open_state_rw().unwrap();
        let row: (String, String, String) = conn
            .query_row(
                "SELECT role, subject, credential FROM auth_pairing_links WHERE id = ?1",
                params![unlabeled_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row.0, "client");
        assert_eq!(row.1, "one-time-token");
        drop(conn);

        let listed = pairing_links(bearer_headers(&owner_token)).await;
        assert_eq!(listed.status(), StatusCode::OK);
        let listed = response_json(listed).await;
        let links = listed["links"].as_array().unwrap();
        let unlabeled_entry = links
            .iter()
            .find(|entry| entry["id"] == unlabeled_id)
            .expect("unlabeled link listed");
        assert_eq!(unlabeled_entry["role"], "client");
        assert_eq!(unlabeled_entry["subject"], "one-time-token");
        assert!(unlabeled_entry.get("label").is_none());
        assert!(unlabeled_entry.get("consumed").is_none());
        assert!(unlabeled_entry["credential"].as_str().is_some());
        let labeled_entry = links
            .iter()
            .find(|entry| entry["id"] == labeled_id)
            .expect("labeled link listed");
        assert_eq!(labeled_entry["label"], "Phone");

        for raw in ["{", "{}", r#"{"id":"   "}"#, r#"{"id":1}"#] {
            let response = pairing_links_revoke(
                bearer_headers(&owner_token),
                Bytes::from(raw),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw}");
            assert_eq!(
                response_json(response).await["error"],
                "Invalid revoke pairing link payload."
            );
        }

        let missing = pairing_links_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"id": "missing"}).to_string()),
        )
        .await;
        assert_eq!(response_json(missing).await, json!({ "revoked": false }));

        let revoked = pairing_links_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"id": unlabeled_id}).to_string()),
        )
        .await;
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(response_json(revoked).await, json!({ "revoked": true }));

        let already = pairing_links_revoke(
            bearer_headers(&owner_token),
            Bytes::from(json!({"id": unlabeled_id}).to_string()),
        )
        .await;
        assert_eq!(response_json(already).await, json!({ "revoked": false }));
    }

    #[tokio::test]
    async fn clients_list_returns_upstream_shape_for_owner() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-clients-shape");
        let owner_token = seed_session(
            "shape-owner",
            "owner-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        let client_token = seed_session(
            "shape-client",
            "client-user",
            "client",
            "browser-session-cookie",
            "local",
        );

        let response = clients(bearer_headers(&owner_token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        let rows = body["clients"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        // Owner sessions sort ahead of client sessions.
        assert_eq!(rows[0]["sessionId"], "shape-owner");
        assert!(rows[0].get("sessionMethod").is_none());
        assert_eq!(rows[0]["method"], "bearer-session-token");
        assert_eq!(rows[0]["current"], true);
        assert_eq!(rows[0]["connected"], false);
        assert_eq!(rows[0]["client"]["deviceType"], "desktop");
        assert_eq!(rows[0]["client"]["os"], "Windows");
        assert_eq!(rows[0]["client"]["browser"], "Chrome");
        assert_eq!(rows[0]["client"]["ipAddress"], "10.0.0.2");
        assert_eq!(rows[0]["client"]["userAgent"], "Test UA");
        assert_eq!(rows[0]["client"]["label"], "Laptop");
        assert_eq!(rows[1]["sessionId"], "shape-client");
        assert_eq!(rows[1]["current"], false);

        let _ = client_token;
    }

    fn insert_active_link(credential: &str, method: &str, access_origin: &str) {
        let conn = open_state_rw().unwrap();
        conn.execute(
            "INSERT INTO auth_pairing_links (id, credential, method, role, subject, label, created_at, expires_at, access_origin) VALUES (?1,?2,?3,'client','one-time-token',NULL,?4,?5,?6)",
            params![uuid_v4(), credential, method, now_iso(), iso_plus_ms(60 * 60 * 1000), access_origin],
        )
        .unwrap();
    }

    fn auth_session_count() -> i64 {
        open_state_rw()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM auth_sessions", [], |row| row.get(0))
            .unwrap()
    }

    fn pairing_link_count() -> i64 {
        open_state_rw()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM auth_pairing_links", [], |row| row.get(0))
            .unwrap()
    }

    fn content_length_headers(length: usize) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_LENGTH,
            length.to_string().parse().unwrap(),
        );
        headers
    }

    fn merge_headers(mut base: HeaderMap, extra: &HeaderMap) -> HeaderMap {
        for (name, value) in extra.iter() {
            base.insert(name.clone(), value.clone());
        }
        base
    }

    async fn assert_invalid_bootstrap_payload(response: Response, label: &str) {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{label}");
        assert_eq!(
            response_json(response).await,
            json!({ "error": INVALID_BOOTSTRAP_PAYLOAD_ERROR }),
            "{label}"
        );
    }

    async fn assert_invalid_bootstrap_credential(response: Response, label: &str) {
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{label}");
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Invalid bootstrap credential." }),
            "{label}"
        );
    }

    async fn assert_body_too_large(response: Response, label: &str) {
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE, "{label}");
        assert_eq!(
            response_json(response).await,
            json!({ "error": REQUEST_BODY_TOO_LARGE_ERROR }),
            "{label}"
        );
    }

    #[tokio::test]
    async fn bootstrap_and_bearer_payload_validation_matches_upstream_schema() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-bootstrap-payload");
        let baseline = auth_session_count();

        for raw in [
            "",
            "{",
            "tru",
            "null",
            "[]",
            "\"VALIDTOKEN12\"",
            "5",
            "{}",
            r#"{"credential":null}"#,
            r#"{"credential":5}"#,
            r#"{"credential":[]}"#,
            r#"{"credential":{}}"#,
            r#"{"credential":true}"#,
            r#"{"credential":"   "}"#,
        ] {
            let response = bootstrap(HeaderMap::new(), Bytes::from(raw)).await;
            assert_invalid_bootstrap_payload(response, raw).await;
            let response = bootstrap_bearer(HeaderMap::new(), Bytes::from(raw)).await;
            assert_invalid_bootstrap_payload(response, raw).await;
        }
        assert_eq!(auth_session_count(), baseline, "invalid payloads must not issue sessions");

        for credential in ["UNKNOWNTOKEN", "validtoken12"] {
            let body = json!({ "credential": credential }).to_string();
            let response = bootstrap(HeaderMap::new(), Bytes::from(body.clone())).await;
            assert_invalid_bootstrap_credential(response, credential).await;
            let response = bootstrap_bearer(HeaderMap::new(), Bytes::from(body)).await;
            assert_invalid_bootstrap_credential(response, credential).await;
        }
        assert_eq!(auth_session_count(), baseline, "unknown credentials must not issue sessions");
    }

    #[tokio::test]
    async fn bootstrap_and_bearer_reject_oversized_json_bodies_before_exchange() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-bootstrap-oversize");
        let baseline = auth_session_count();
        let valid_credential = "OVERSIZETOKN";
        insert_active_link(valid_credential, "browser-session-cookie", "local");
        let oversized_body =
            json!({ "credential": "x".repeat(AUTH_JSON_BODY_MAX_BYTES) }).to_string();
        assert!(oversized_body.len() > AUTH_JSON_BODY_MAX_BYTES);

        let mut declared = HeaderMap::new();
        declared.insert(
            header::CONTENT_LENGTH,
            oversized_body.len().to_string().parse().unwrap(),
        );
        let mut understated = HeaderMap::new();
        understated.insert(header::CONTENT_LENGTH, "10".parse().unwrap());

        for (label, headers, body) in [
            ("declared", declared.clone(), Bytes::new()),
            ("streamed", HeaderMap::new(), Bytes::from(oversized_body.clone())),
            ("understated", understated.clone(), Bytes::from(oversized_body.clone())),
        ] {
            let response = bootstrap(headers, body).await;
            assert_body_too_large(response, label).await;
            let bearer_headers = match label {
                "declared" => declared.clone(),
                "understated" => understated.clone(),
                _ => HeaderMap::new(),
            };
            let response = bootstrap_bearer(bearer_headers, Bytes::from(oversized_body.clone())).await;
            assert_body_too_large(response, label).await;
        }
        assert_eq!(auth_session_count(), baseline, "oversized bodies must not issue sessions");

        // Exactly the cap is allowed by the declared-length check; a
        // non-numeric length is treated as zero like `Number(value)` → NaN.
        for declared_length in [
            AUTH_JSON_BODY_MAX_BYTES.to_string(),
            "not-a-number".to_string(),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_LENGTH,
                declared_length.parse().unwrap(),
            );
            let response = bootstrap(
                headers,
                Bytes::from(json!({ "credential": "UNKNOWNTOKEN" }).to_string()),
            )
            .await;
            assert_invalid_bootstrap_credential(response, &declared_length).await;
        }
        assert_eq!(auth_session_count(), baseline);
    }

    #[tokio::test]
    async fn bootstrap_exchange_success_shape_and_cookie_are_unchanged() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-bootstrap-shape");
        let credential = "SHAPETOKEN12";
        insert_active_link(credential, "browser-session-cookie", "local");

        let mut headers = HeaderMap::new();
        headers.insert(header::USER_AGENT, "Test UA".parse().unwrap());
        let response = bootstrap(
            headers,
            Bytes::from(json!({ "credential": format!("  {credential}  ") }).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.starts_with(&format!("{}=", session_cookie_name())));
        assert!(cookie.contains("Path=/"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        let body = response_json(response).await;
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["role"], "client");
        assert_eq!(body["sessionMethod"], "browser-session-cookie");
        assert!(body["expiresAt"].as_str().is_some());
        assert!(body.get("sessionToken").is_none());

        let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1;
        let session = authenticate(&cookie_headers(token)).expect("bootstrap session");
        assert_eq!(session.role, "client");
        assert_eq!(session.method, "browser-session-cookie");
        assert_eq!(session.access_origin.as_deref(), Some("local"));
    }

    #[tokio::test]
    async fn bearer_exchange_success_shape_is_unchanged() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-bearer-shape");
        let credential = "BEARERTOKEN1";
        insert_active_link(credential, "browser-session-cookie", "remote");

        let response = bootstrap_bearer(
            HeaderMap::new(),
            Bytes::from(json!({ "credential": credential }).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        let body = response_json(response).await;
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["role"], "client");
        assert_eq!(body["sessionMethod"], "bearer-session-token");
        assert!(body["expiresAt"].as_str().is_some());
        let session_token = body["sessionToken"].as_str().expect("session token");

        let session = authenticate(&bearer_headers(session_token)).expect("bearer session");
        assert_eq!(session.role, "client");
        assert_eq!(session.method, "bearer-session-token");
        assert_eq!(session.access_origin.as_deref(), Some("remote"));
    }

    #[tokio::test]
    async fn auth_mutation_routes_reject_oversized_declared_and_buffered_bodies() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-mutation-oversize");
        let owner_token = seed_session(
            "oversize-owner",
            "owner-user",
            "owner",
            "bearer-session-token",
            "local",
        );
        let oversized_body = json!({ "label": "x".repeat(AUTH_JSON_BODY_MAX_BYTES) }).to_string();
        assert!(oversized_body.len() > AUTH_JSON_BODY_MAX_BYTES);
        let baseline_links = pairing_link_count();
        let baseline_sessions = auth_session_count();

        let cases = [
            (
                "declared",
                content_length_headers(oversized_body.len()),
                Bytes::new(),
            ),
            (
                "streamed",
                HeaderMap::new(),
                Bytes::from(oversized_body.clone()),
            ),
            (
                "understated",
                content_length_headers(10),
                Bytes::from(oversized_body.clone()),
            ),
        ];
        for (label, extra_headers, body) in cases {
            let response = pairing_token(
                merge_headers(bearer_headers(&owner_token), &extra_headers),
                body.clone(),
            )
            .await;
            assert_body_too_large(response, &format!("pairing-token {label}")).await;

            let response = clients_revoke(
                merge_headers(bearer_headers(&owner_token), &extra_headers),
                body.clone(),
            )
            .await;
            assert_body_too_large(response, &format!("clients-revoke {label}")).await;

            let response = pairing_links_revoke(
                merge_headers(bearer_headers(&owner_token), &extra_headers),
                body.clone(),
            )
            .await;
            assert_body_too_large(response, &format!("pairing-links-revoke {label}")).await;
        }
        assert_eq!(pairing_link_count(), baseline_links);
        assert_eq!(auth_session_count(), baseline_sessions);
    }

    #[tokio::test]
    async fn auth_mutation_routes_return_exact_validation_errors_and_preserve_success_shapes() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-mutation-validation");
        let owner = bearer_headers(&seed_session(
            "validation-owner",
            "owner-user",
            "owner",
            "bearer-session-token",
            "local",
        ));

        for raw in [
            "{",
            "[]",
            "null",
            "5",
            "\"text\"",
            r#"{"label":5}"#,
            r#"{"label":"   "}"#,
            r#"{"label":null}"#,
        ] {
            let response = pairing_token(owner.clone(), Bytes::from(raw)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw}");
            assert_eq!(
                response_json(response).await["error"],
                INVALID_PAIRING_CREDENTIAL_PAYLOAD_ERROR
            );
        }

        for raw in [
            "{",
            "[]",
            "null",
            "5",
            "\"text\"",
            "{}",
            r#"{"sessionId":"   "}"#,
            r#"{"sessionId":5}"#,
            r#"{"sessionId":null}"#,
        ] {
            let response = clients_revoke(owner.clone(), Bytes::from(raw)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw}");
            assert_eq!(
                response_json(response).await["error"],
                INVALID_REVOKE_CLIENT_PAYLOAD_ERROR
            );
        }

        for raw in [
            "{",
            "[]",
            "null",
            "5",
            "\"text\"",
            "{}",
            r#"{"id":"   "}"#,
            r#"{"id":1}"#,
            r#"{"id":null}"#,
        ] {
            let response = pairing_links_revoke(owner.clone(), Bytes::from(raw)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{raw}");
            assert_eq!(
                response_json(response).await["error"],
                INVALID_REVOKE_PAIRING_LINK_PAYLOAD_ERROR
            );
        }

        let unlabeled = pairing_token(owner.clone(), Bytes::from("{}")).await;
        assert_eq!(unlabeled.status(), StatusCode::OK);
        let unlabeled = response_json(unlabeled).await;
        assert!(unlabeled.get("label").is_none());
        assert!(unlabeled["id"].as_str().is_some());
        assert!(unlabeled["credential"].as_str().is_some());
        assert!(unlabeled["expiresAt"].as_str().is_some());
        let link_id = unlabeled["id"].as_str().unwrap().to_string();

        let labeled = pairing_token(
            owner.clone(),
            Bytes::from(json!({ "label": "  Phone  " }).to_string()),
        )
        .await;
        assert_eq!(labeled.status(), StatusCode::OK);
        let labeled = response_json(labeled).await;
        assert_eq!(labeled["label"], "Phone");
        assert!(labeled["id"].as_str().is_some());
        assert!(labeled["credential"].as_str().is_some());
        assert!(labeled["expiresAt"].as_str().is_some());

        let revoked = pairing_links_revoke(
            owner.clone(),
            Bytes::from(json!({ "id": link_id }).to_string()),
        )
        .await;
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(response_json(revoked).await, json!({ "revoked": true }));

        let target_token = seed_session(
            "validation-target",
            "target-user",
            "client",
            "browser-session-cookie",
            "local",
        );
        let revoked = clients_revoke(
            owner.clone(),
            Bytes::from(json!({ "sessionId": "validation-target" }).to_string()),
        )
        .await;
        assert_eq!(revoked.status(), StatusCode::OK);
        assert_eq!(response_json(revoked).await, json!({ "revoked": true }));
        let target_state = response_json(session_state(cookie_headers(&target_token)).await).await;
        assert_eq!(target_state["authenticated"], false);
    }

    #[tokio::test]
    async fn bootstrap_credential_lookup_is_case_sensitive_and_trims() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-bootstrap-case");
        let credential = "CASEUPPER12";
        insert_active_link(credential, "browser-session-cookie", "local");
        let baseline = auth_session_count();

        for route in ["cookie", "bearer"] {
            let body = json!({ "credential": credential.to_lowercase() }).to_string();
            let response = if route == "cookie" {
                bootstrap(HeaderMap::new(), Bytes::from(body)).await
            } else {
                bootstrap_bearer(HeaderMap::new(), Bytes::from(body)).await
            };
            assert_invalid_bootstrap_credential(response, route).await;
        }
        assert_eq!(auth_session_count(), baseline);

        let response = bootstrap(
            HeaderMap::new(),
            Bytes::from(json!({ "credential": format!("  {credential}  ") }).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(auth_session_count(), baseline + 1);
    }

    #[test]
    fn session_cookie_name_matches_runtime_mode() {
        assert_eq!(resolve_session_cookie_name(false, 8580), "synara_session");
        assert_eq!(
            resolve_session_cookie_name(true, 8580),
            "synara_session_8580"
        );
        assert_eq!(
            resolve_session_cookie_name(true, 8080),
            "synara_session_8080"
        );
    }

    fn startup_inputs(
        mode: Option<&str>,
        host: Option<&str>,
        port: Option<&str>,
        auth_token: Option<&str>,
        public_url: Option<&str>,
        ssh_forward_port: Option<&str>,
    ) -> StartupAccessInputs {
        StartupAccessInputs {
            mode: mode.map(str::to_string),
            host: host.map(str::to_string),
            port: port.map(str::to_string),
            auth_token: auth_token.map(str::to_string),
            public_url: public_url.map(str::to_string),
            ssh_forward_port: ssh_forward_port.map(str::to_string),
        }
    }

    #[test]
    fn startup_access_defaults_match_rune_process_configuration() {
        let access = StartupAccess::resolve(StartupAccessInputs::default());
        assert!(!access.desktop_mode);
        assert_eq!(access.host, DEFAULT_SERVER_HOST);
        assert_eq!(access.port, DEFAULT_SERVER_PORT);
        assert_eq!(access.auth_token, None);
        assert_eq!(access.public_url, None);
        assert_eq!(access.ssh_forward_port, None);
        assert_eq!(access.session_cookie_name(), "synara_session");
        assert_eq!(
            access.auth_descriptor(),
            json!({
                "policy": "loopback-browser",
                "bootstrapMethods": ["one-time-token"],
                "sessionMethods": ["browser-session-cookie", "bearer-session-token"],
                "sessionCookieName": "synara_session",
            })
        );
        assert!(!access.requires_websocket_authentication());
        assert!(!access.cookie_secure());
        assert!(!access.is_trusted_local_server_token(None));

        let blank = StartupAccess::resolve(startup_inputs(
            Some("web"),
            Some("   "),
            Some("not-a-port"),
            Some("  "),
            Some("   "),
            Some(""),
        ));
        assert_eq!(blank, access);
    }

    #[test]
    fn startup_access_classifies_loopback_wildcard_and_remote_hosts() {
        let cases = [
            (None, "127.0.0.1", true, "loopback-browser"),
            (Some(""), "127.0.0.1", true, "loopback-browser"),
            (Some("localhost"), "localhost", true, "loopback-browser"),
            (Some("127.0.0.1"), "127.0.0.1", true, "loopback-browser"),
            (Some("[::1]"), "[::1]", true, "loopback-browser"),
            (Some("0.0.0.0"), "0.0.0.0", false, "remote-reachable"),
            (Some("::"), "::", false, "remote-reachable"),
            (Some("[::]"), "[::]", false, "remote-reachable"),
            (
                Some("192.168.1.50"),
                "192.168.1.50",
                false,
                "remote-reachable",
            ),
            (
                Some("machine.tailnet.ts.net"),
                "machine.tailnet.ts.net",
                false,
                "remote-reachable",
            ),
        ];
        for (host, expected_host, loopback, policy) in cases {
            let web = StartupAccess::resolve(startup_inputs(None, host, None, None, None, None));
            assert_eq!(web.host, expected_host);
            assert_eq!(web.auth_descriptor()["policy"], policy, "web host={host:?}");
            assert_eq!(
                web.requires_websocket_authentication(),
                !loopback,
                "web host={host:?}"
            );

            let desktop = StartupAccess::resolve(startup_inputs(
                Some("desktop"),
                host,
                Some("8580"),
                None,
                None,
                None,
            ));
            let expected_desktop_policy = if loopback {
                "desktop-managed-local"
            } else {
                "remote-reachable"
            };
            let expected_bootstrap = if loopback {
                json!(["desktop-bootstrap"])
            } else {
                json!(["desktop-bootstrap", "one-time-token"])
            };
            assert_eq!(
                desktop.auth_descriptor()["policy"],
                expected_desktop_policy,
                "desktop host={host:?}"
            );
            assert_eq!(
                desktop.auth_descriptor()["bootstrapMethods"],
                expected_bootstrap,
                "desktop host={host:?}"
            );
            assert_eq!(
                desktop.auth_descriptor()["sessionCookieName"],
                "synara_session_8580"
            );
            assert_eq!(
                desktop.requires_websocket_authentication(),
                !loopback,
                "desktop host={host:?}"
            );
        }
    }

    #[test]
    fn startup_access_cookie_names_follow_mode_and_configured_port() {
        let web = StartupAccess::resolve(startup_inputs(
            Some("web"),
            None,
            Some("3773"),
            None,
            None,
            None,
        ));
        assert_eq!(web.session_cookie_name(), "synara_session");
        assert_eq!(web.auth_descriptor()["sessionCookieName"], "synara_session");

        let desktop = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            None,
            Some("3773"),
            None,
            None,
            None,
        ));
        assert_eq!(desktop.session_cookie_name(), "synara_session_3773");
        assert_eq!(
            desktop.auth_descriptor()["sessionCookieName"],
            "synara_session_3773"
        );

        let defaulted_desktop = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            None,
            None,
            None,
            None,
            None,
        ));
        assert_eq!(defaulted_desktop.port, DEFAULT_SERVER_PORT);
        assert_eq!(
            defaulted_desktop.session_cookie_name(),
            format!("synara_session_{DEFAULT_SERVER_PORT}")
        );

        let unknown_mode = StartupAccess::resolve(startup_inputs(
            Some("anything-else"),
            None,
            Some("9000"),
            None,
            None,
            None,
        ));
        assert_eq!(unknown_mode.session_cookie_name(), "synara_session");
    }

    #[test]
    fn startup_access_remote_inputs_drive_admission_secure_cookies_and_local_token() {
        let loopback_desktop = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            Some("127.0.0.1"),
            Some("8580"),
            None,
            None,
            None,
        ));
        assert!(!loopback_desktop.requires_websocket_authentication());
        assert!(!loopback_desktop.cookie_secure());
        assert!(!loopback_desktop.is_trusted_local_server_token(Some("private-token")));

        let token_access = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            Some("127.0.0.1"),
            Some("8580"),
            Some("private-token"),
            None,
            None,
        ));
        assert!(token_access.requires_websocket_authentication());
        assert!(!token_access.cookie_secure());
        assert!(token_access.is_trusted_local_server_token(Some("private-token")));
        assert!(!token_access.is_trusted_local_server_token(Some("wrong-token")));
        assert!(!token_access.is_trusted_local_server_token(None));
        // The token changes remote authorization, not the auth descriptor.
        assert_eq!(
            token_access.auth_descriptor()["policy"],
            "desktop-managed-local"
        );

        let public_access = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            Some("127.0.0.1"),
            Some("8580"),
            Some("private-token"),
            Some("https://synara.example.test"),
            None,
        ));
        assert!(public_access.requires_websocket_authentication());
        assert!(public_access.cookie_secure());
        assert!(
            !public_access.is_trusted_local_server_token(Some("private-token")),
            "public URL withdraws local token bootstrap authority"
        );

        let ssh_access = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            Some("127.0.0.1"),
            Some("8580"),
            None,
            None,
            Some("4778"),
        ));
        assert_eq!(ssh_access.ssh_forward_port, Some(4778));
        assert!(ssh_access.requires_websocket_authentication());
        assert!(!ssh_access.cookie_secure());

        let wildcard_token = StartupAccess::resolve(startup_inputs(
            Some("desktop"),
            Some("0.0.0.0"),
            Some("8580"),
            Some("private-token"),
            None,
            None,
        ));
        assert!(wildcard_token.requires_websocket_authentication());
        assert!(!wildcard_token.is_trusted_local_server_token(Some("private-token")));

        let web_token = StartupAccess::resolve(startup_inputs(
            Some("web"),
            Some("127.0.0.1"),
            Some("8580"),
            Some("private-token"),
            None,
            None,
        ));
        assert!(web_token.requires_websocket_authentication());
        assert_eq!(web_token.auth_descriptor()["policy"], "loopback-browser");
    }

    #[test]
    fn cli_auth_token_supports_upstream_flags_and_aliases() {
        let args = |items: &[&str]| {
            items
                .iter()
                .map(|item| item.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(cli_auth_token(&args(&["app"])), None);
        assert_eq!(
            cli_auth_token(&args(&["app", "--auth-token", "cli-token"])).as_deref(),
            Some("cli-token")
        );
        assert_eq!(
            cli_auth_token(&args(&["app", "--auth-token=cli-token"])).as_deref(),
            Some("cli-token")
        );
        assert_eq!(
            cli_auth_token(&args(&["app", "--token", "alias-token"])).as_deref(),
            Some("alias-token")
        );
        assert_eq!(
            cli_auth_token(&args(&["app", "--token=alias-token"])).as_deref(),
            Some("alias-token")
        );
        assert_eq!(cli_auth_token(&args(&["app", "--auth-token", "   "])), None);
    }

    #[test]
    fn session_cookie_parser_accepts_only_exact_non_empty_name() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "other=1; synara_session = abc ; synara_session_8580 = def"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            session_cookie_token(&headers, "synara_session").as_deref(),
            Some("abc")
        );
        assert_eq!(
            session_cookie_token(&headers, "synara_session_8580").as_deref(),
            Some("def")
        );
        assert_eq!(session_cookie_token(&headers, "synara_session_x"), None);
        let mut empty = HeaderMap::new();
        empty.insert(header::COOKIE, "synara_session=".parse().unwrap());
        assert_eq!(session_cookie_token(&empty, "synara_session"), None);
    }

    #[tokio::test]
    async fn http_transport_cookie_name_follows_runtime_mode_and_ignores_empty_values() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-transport-cookie");
        let cookie_name = session_cookie_name();
        let other_name = if cookie_name == "synara_session" {
            "synara_session_8580"
        } else {
            "synara_session"
        };
        let token = seed_session(
            "transport-cookie",
            "cookie-user",
            "owner",
            "browser-session-cookie",
            "local",
        );

        let mut empty_cookie = HeaderMap::new();
        empty_cookie.insert(
            header::COOKIE,
            format!("other=1; {cookie_name}=; theme=dark").parse().unwrap(),
        );
        let response = logout(empty_cookie).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Authentication required." })
        );

        let mut wrong_name = HeaderMap::new();
        wrong_name.insert(
            header::COOKIE,
            format!("{other_name}={token}").parse().unwrap(),
        );
        let response = logout(wrong_name).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Authentication required." })
        );

        let mut valid_cookie = HeaderMap::new();
        valid_cookie.insert(
            header::COOKIE,
            format!("other=1; {cookie_name} = {token} ; theme=dark")
                .parse()
                .unwrap(),
        );
        let state = response_json(session_state(valid_cookie).await).await;
        assert_eq!(state["authenticated"], true);
    }

    #[tokio::test]
    async fn http_transport_expired_and_revoked_credentials_are_unauthorized() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-transport-expired");
        let expired_token = seed_session(
            "transport-expired",
            "expired-user",
            "owner",
            "browser-session-cookie",
            "local",
        );
        let revoked_token = seed_session(
            "transport-revoked",
            "revoked-user",
            "owner",
            "browser-session-cookie",
            "local",
        );
        {
            let conn = open_state_rw().unwrap();
            conn.execute(
                "UPDATE auth_sessions SET expires_at = '2000-01-01T00:00:00.000Z' WHERE session_id = 'transport-expired'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE auth_sessions SET revoked_at = '2026-01-01T00:00:00.000Z' WHERE session_id = 'transport-revoked'",
                [],
            )
            .unwrap();
        }

        for token in [
            expired_token.as_str(),
            revoked_token.as_str(),
            "not-a-valid-token",
        ] {
            let response = logout(bearer_headers(token)).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                response_json(response).await,
                json!({ "error": "Unauthorized request." })
            );
        }

        let missing = logout(HeaderMap::new()).await;
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(missing).await,
            json!({ "error": "Authentication required." })
        );
    }

    #[tokio::test]
    async fn websocket_upgrade_transport_matches_query_ticket_precedence() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-ws-transport");
        let token = seed_session(
            "ws-transport",
            "ws-user",
            "owner",
            "browser-session-cookie",
            "local",
        );
        let other_token = seed_session(
            "ws-transport-other",
            "ws-other-user",
            "owner",
            "browser-session-cookie",
            "local",
        );

        let Err(response) = authenticate_websocket_upgrade(&HeaderMap::new(), None) else {
            panic!("missing credential must be rejected");
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Authentication required." })
        );

        let mut empty_cookie = HeaderMap::new();
        empty_cookie.insert(
            header::COOKIE,
            format!("{}=", session_cookie_name()).parse().unwrap(),
        );
        let Err(response) = authenticate_websocket_upgrade(&empty_cookie, None) else {
            panic!("empty cookie must be treated as absent");
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Authentication required." })
        );

        let cookie = cookie_headers(&token);
        let session = match authenticate_websocket_upgrade(&cookie, Some("   ")) {
            Ok(session) => session,
            Err(response) => panic!("blank wsToken must fall back: {}", response.status()),
        };
        assert_eq!(session.session_id, "ws-transport");
        assert_eq!(session.credential_source, CredentialSource::Cookie);
        assert!(matches!(
            authenticate_websocket_upgrade(&cookie, Some("")),
            Ok(session) if session.session_id == "ws-transport"
        ));

        let mut bearer_and_cookie = cookie.clone();
        bearer_and_cookie.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        let session = match authenticate_websocket_upgrade(&bearer_and_cookie, Some("")) {
            Ok(session) => session,
            Err(response) => panic!("fallback bearer rejected: {}", response.status()),
        };
        assert_eq!(session.credential_source, CredentialSource::Bearer);

        let Err(response) =
            authenticate_websocket_upgrade(&cookie, Some("not-a-valid-ticket"))
        else {
            panic!("explicit invalid wsToken must not fall back to cookie");
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Unauthorized request." })
        );

        let mut invalid_cookie = HeaderMap::new();
        invalid_cookie.insert(
            header::COOKIE,
            format!("{}=bogus", session_cookie_name()).parse().unwrap(),
        );
        let Err(response) = authenticate_websocket_upgrade(&invalid_cookie, None) else {
            panic!("invalid cookie must be rejected");
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Unauthorized request." })
        );

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (ticket, _) =
            auth_sessions::issue_websocket_ticket("ws-transport", now_ms + 60_000).unwrap();
        let session = match authenticate_websocket_upgrade(&HeaderMap::new(), Some(&ticket)) {
            Ok(session) => session,
            Err(response) => panic!("valid ticket rejected: {}", response.status()),
        };
        assert_eq!(session.session_id, "ws-transport");
        assert_eq!(session.credential_source, CredentialSource::Cookie);

        let Err(response) = authenticate_websocket_upgrade(&HeaderMap::new(), Some(&ticket))
        else {
            panic!("replayed ticket must be rejected");
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Unauthorized request." })
        );

        let (padded_ticket, _) =
            auth_sessions::issue_websocket_ticket("ws-transport", now_ms + 60_000).unwrap();
        let padded = format!("  {padded_ticket}  ");
        let Err(response) =
            authenticate_websocket_upgrade(&HeaderMap::new(), Some(padded.as_str()))
        else {
            panic!("padded ticket must be rejected as untrimmed credential");
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await,
            json!({ "error": "Unauthorized request." })
        );

        let (other_ticket, _) =
            auth_sessions::issue_websocket_ticket("ws-transport-other", now_ms + 60_000).unwrap();
        let session = match authenticate_websocket_upgrade(
            &cookie_headers(&other_token),
            Some(&other_ticket),
        ) {
            Ok(session) => session,
            Err(response) => panic!("valid ticket rejected: {}", response.status()),
        };
        assert_eq!(session.session_id, "ws-transport-other");
        let _ = token;
    }

    #[test]
    fn auth_descriptor_matches_upstream_policy_matrix() {
        let expected_methods = json!(["browser-session-cookie", "bearer-session-token"]);
        let cases = [
            (
                true,
                Some("127.0.0.1"),
                3773u16,
                "desktop-managed-local",
                json!(["desktop-bootstrap"]),
                "synara_session_3773",
            ),
            (
                true,
                Some("0.0.0.0"),
                3773,
                "remote-reachable",
                json!(["desktop-bootstrap", "one-time-token"]),
                "synara_session_3773",
            ),
            (
                false,
                Some("localhost"),
                3773,
                "loopback-browser",
                json!(["one-time-token"]),
                "synara_session",
            ),
            (
                false,
                Some("192.168.1.50"),
                3773,
                "remote-reachable",
                json!(["one-time-token"]),
                "synara_session",
            ),
            (
                false,
                None,
                3773,
                "loopback-browser",
                json!(["one-time-token"]),
                "synara_session",
            ),
            (
                true,
                Some("[::1]"),
                8580,
                "desktop-managed-local",
                json!(["desktop-bootstrap"]),
                "synara_session_8580",
            ),
            (
                true,
                Some("::"),
                8580,
                "remote-reachable",
                json!(["desktop-bootstrap", "one-time-token"]),
                "synara_session_8580",
            ),
            (
                false,
                Some("[::]"),
                8580,
                "remote-reachable",
                json!(["one-time-token"]),
                "synara_session",
            ),
        ];
        for (desktop, host, port, policy, bootstrap, cookie) in cases {
            assert_eq!(
                resolve_auth_descriptor(desktop, host, port),
                json!({
                    "policy": policy,
                    "bootstrapMethods": bootstrap,
                    "sessionMethods": expected_methods,
                    "sessionCookieName": cookie,
                }),
                "desktop={desktop} host={host:?} port={port}"
            );
        }
    }

    #[tokio::test]
    async fn session_state_matches_upstream_shape_descriptor_and_claim_expiry() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-session-state-shape");
        let session_id = "session-state-shape";
        {
            let conn = open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'shape-user','owner','bearer-session-token',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
                params![session_id],
            )
            .unwrap();
        }
        // The response expiry tracks the token claim, not the later row bound.
        let claim_expires_ms = 2_000_000_000_000u64;
        let token = auth_sessions::issue_session_token_with_expiry(
            session_id,
            "shape-user",
            "owner",
            "bearer-session-token",
            claim_expires_ms,
        )
        .expect("token");

        let response = session_state(bearer_headers(&token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body,
            json!({
                "authenticated": true,
                "auth": auth_descriptor(),
                "role": "owner",
                "sessionMethod": "bearer-session-token",
                "expiresAt": iso_from_millis(claim_expires_ms),
            })
        );
        assert_eq!(body.as_object().unwrap().len(), 5);
        assert!(body.get("subject").is_none());
        assert_ne!(body["expiresAt"], "2099-01-01T00:00:00.000Z");

        for headers in [HeaderMap::new(), bearer_headers("not-a-valid-token")] {
            let response = session_state(headers).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = response_json(response).await;
            assert_eq!(
                body,
                json!({
                    "authenticated": false,
                    "auth": auth_descriptor(),
                })
            );
            assert_eq!(body.as_object().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn session_state_keeps_remote_identity_while_admission_refuses() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-auth-session-state-remote");
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);

        let lease = issue_remote_lease("remote-user", 60_000, "Remote lease").expect("lease");
        let denied = clients(bearer_headers(&lease.token)).await;
        assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);

        let claims: Value = serde_json::from_slice(
            &auth_sessions::base64url_decode(lease.token.split_once('.').unwrap().0).unwrap(),
        )
        .unwrap();
        let claim_expires_ms = claims["exp"].as_u64().unwrap();
        let response = session_state(bearer_headers(&lease.token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(
            body,
            json!({
                "authenticated": true,
                "auth": auth_descriptor(),
                "role": "client",
                "sessionMethod": "bearer-session-token",
                "expiresAt": iso_from_millis(claim_expires_ms),
            })
        );
        assert!(body.get("subject").is_none());

        let response = session_state(bearer_headers("not-a-valid-token")).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await,
            json!({
                "authenticated": false,
                "auth": auth_descriptor(),
            })
        );
    }

    #[tokio::test]
    async fn desktop_loopback_startup_token_bootstraps_local_owner_sessions() {
        let _env_lock = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let env = StartupEnvGuard::new();
        env.clear_all();
        env.set("SYNARA_MODE", "desktop");
        env.set("SYNARA_HOST", "127.0.0.1");
        env.set("PORT", "8580");
        env.set("SYNARA_AUTH_TOKEN", "private-desktop-startup-token");
        let _home = HomeGuard::new("synara-auth-startup-token");
        let baseline = auth_session_count();

        let response = bootstrap(
            HeaderMap::new(),
            Bytes::from(json!({"credential": "  private-desktop-startup-token  "}).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.starts_with("synara_session_8580="), "{cookie}");
        assert!(!cookie.contains("; Secure"), "{cookie}");
        let body = response_json(response).await;
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["role"], "owner");
        assert_eq!(body["sessionMethod"], "browser-session-cookie");
        let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1;
        let session = authenticate(&cookie_headers(token)).expect("trusted local cookie session");
        assert_eq!(session.access_origin.as_deref(), Some("local"));
        {
            let conn = open_state_rw().unwrap();
            let identity: (String, String, String) = conn
                .query_row(
                    "SELECT subject, role, method FROM auth_sessions WHERE session_id = ?1",
                    params![session.session_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                identity,
                (
                    "desktop-bootstrap".to_string(),
                    "owner".to_string(),
                    "browser-session-cookie".to_string()
                )
            );
        }
        assert_eq!(pairing_link_count(), 0);

        let response = bootstrap_bearer(
            HeaderMap::new(),
            Bytes::from(json!({"credential": "private-desktop-startup-token"}).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["authenticated"], true);
        assert_eq!(body["role"], "owner");
        assert_eq!(body["sessionMethod"], "bearer-session-token");
        let bearer_token = body["sessionToken"].as_str().expect("session token");
        let bearer = authenticate(&bearer_headers(bearer_token)).expect("trusted local bearer");
        assert_eq!(bearer.access_origin.as_deref(), Some("local"));
        assert_eq!(
            auth_session_count(),
            baseline + 2,
            "both trusted startup token routes issue sessions"
        );
    }

    #[tokio::test]
    async fn public_url_marks_session_cookies_secure_and_withdraws_startup_token_authority() {
        let _env_lock = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let env = StartupEnvGuard::new();
        env.clear_all();
        env.set("SYNARA_MODE", "desktop");
        env.set("SYNARA_HOST", "127.0.0.1");
        env.set("PORT", "8580");
        env.set("SYNARA_AUTH_TOKEN", "private-desktop-startup-token");
        env.set("SYNARA_PUBLIC_URL", "https://synara.example.test");
        let _home = HomeGuard::new("synara-auth-startup-public");

        let response = bootstrap(
            HeaderMap::new(),
            Bytes::from(json!({"credential": "private-desktop-startup-token"}).to_string()),
        )
        .await;
        assert_invalid_bootstrap_credential(response, "public URL startup token").await;
        let response = bootstrap_bearer(
            HeaderMap::new(),
            Bytes::from(json!({"credential": "private-desktop-startup-token"}).to_string()),
        )
        .await;
        assert_invalid_bootstrap_credential(response, "public URL bearer startup token").await;

        let credential = "PAIRSECURETK";
        insert_active_link(credential, "browser-session-cookie", "local");
        let response = bootstrap(
            HeaderMap::new(),
            Bytes::from(json!({"credential": credential}).to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(cookie.starts_with("synara_session_8580="), "{cookie}");
        assert!(cookie.contains("; Secure"), "{cookie}");
        let body = response_json(response).await;
        assert_eq!(body["role"], "client");
        let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1;

        let state = response_json(session_state(cookie_headers(token)).await).await;
        assert_eq!(state["authenticated"], true);
        assert_eq!(state["auth"]["policy"], "desktop-managed-local");

        let response = logout(bearer_headers(token)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let expired = response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(expired.starts_with("synara_session_8580=;"), "{expired}");
        assert!(expired.contains("; Secure"), "{expired}");
    }

    #[tokio::test]
    async fn startup_token_bootstrap_is_rejected_outside_loopback_desktop_mode() {
        let _env_lock = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let env = StartupEnvGuard::new();
        env.clear_all();
        env.set("PORT", "8580");
        env.set("SYNARA_AUTH_TOKEN", "private-desktop-startup-token");
        let _home = HomeGuard::new("synara-auth-startup-token-scope");
        let baseline = auth_session_count();

        for (mode, host) in [
            ("web", "127.0.0.1"),
            ("desktop", "0.0.0.0"),
            ("desktop", "192.168.1.50"),
        ] {
            env.set("SYNARA_MODE", mode);
            env.set("SYNARA_HOST", host);
            let body =
                Bytes::from(json!({"credential": "private-desktop-startup-token"}).to_string());
            let response = bootstrap(HeaderMap::new(), body.clone()).await;
            assert_invalid_bootstrap_credential(response, &format!("cookie {mode}/{host}")).await;
            let response = bootstrap_bearer(HeaderMap::new(), body).await;
            assert_invalid_bootstrap_credential(response, &format!("bearer {mode}/{host}")).await;
        }
        assert_eq!(auth_session_count(), baseline);
    }
}
