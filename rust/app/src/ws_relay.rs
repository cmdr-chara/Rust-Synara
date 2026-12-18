//! WebSocket relay for the RPC upgrade paths (`/ws`, `/ws/bootstrap`,
//! device/computer frame sockets). Each client upgrade is answered by opening
//! a matching upgrade against the original and piping frames both ways — the
//! byte-level equivalent of the HTTP proxy.
//!
//! `/ws/bootstrap` additionally intercepts `bootstrap.negotiate` requests and
//! answers them natively (same `WsBootstrapNegotiateResult` the HTTP
//! `/ws/negotiate` route produces); every other frame relays upstream.

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as ClientMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;

use crate::state::AppState;

pub(crate) fn rpc_id_key(v: &serde_json::Value) -> String {
    // Effect RPC clients use numeric request ids while the native shell uses
    // string ids; responses must echo the original JSON type verbatim. Internally
    // streams are keyed by this normalized string form either way.
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/ws", get(|s, w, u, h| upgrade(s, w, u, h, false)))
        .route("/ws/bootstrap", get(|s, w, u, h| upgrade(s, w, u, h, true)))
        .route("/ws/computer-frames", get(computer_frames_upgrade))
        .route("/ws/device-frames", get(device_frames_upgrade))
        .route("/ws/host/v2", get(remote_tunnel_upgrade))
        .route("/ws/remote/{host_id}/ws/negotiate", get(remote_negotiate))
        .route("/ws/remote/{host_id}/ws", get(remote_renderer_upgrade))
}

/// Outer remote endpoint: never plaintext RPC — the upgraded socket carries
/// the TLS tunnel exactly as upstream's RemoteTlsServer. Without a paired
/// identity there is nothing to terminate TLS with, so the upgrade refuses.
async fn remote_tunnel_upgrade(State(original): State<AppState>, ws: WebSocketUpgrade) -> Response {
    let state_dir = crate::todo::state_dir();
    let secrets_dir = format!("{state_dir}/secrets");
    let environment_id = crate::server_env::environment_id(&state_dir).unwrap_or_default();
    let path = crate::remote_tls::remote_tls_identity_path(&secrets_dir);
    let identity = match crate::remote_tls::load_remote_tls_identity(&path, &environment_id) {
        Ok(identity) => identity,
        Err(_) => return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let todos = original.todos.clone();
    ws.on_upgrade(move |socket| async move {
        crate::remote_tunnel::drive_tunnel(socket, &identity, move |tls| async move {
            crate::remote_tunnel::serve_inner(tls, todos).await;
        })
        .await;
    })
}

/// Computer frame streaming serves natively when the backend owns the
/// computer; upstream mode relays exactly like every other socket.

pub(crate) fn query_value(uri: &Uri, wanted: &str) -> Option<String> {
    uri.query()?
        .split('&')
        .filter_map(|pair| {
            let (key, raw) = pair.split_once('=').unwrap_or((pair, ""));
            (key == wanted).then(|| urlencoding_decode(raw))
        })
        .next()
}

fn configured_auth_token() -> Option<String> {
    std::env::var("SYNARA_AUTH_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            let args: Vec<String> = std::env::args().collect();
            args.windows(2)
                .find(|pair| pair[0] == "--auth-token")
                .map(|pair| pair[1].clone())
                .or_else(|| {
                    args.iter()
                        .find_map(|arg| arg.strip_prefix("--auth-token=").map(str::to_string))
                })
                .filter(|value| !value.trim().is_empty())
        })
}

fn loopback_host(value: Option<&str>) -> bool {
    let Some(value) = value else { return true };
    matches!(value, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

pub(crate) fn websocket_auth_required() -> bool {
    configured_auth_token().is_some()
        || std::env::var("SYNARA_PUBLIC_URL")
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
        || !loopback_host(std::env::var("SYNARA_HOST").ok().as_deref())
        || std::env::var("SYNARA_SSH_FORWARD_PORT")
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
}

fn trusted_local_legacy_token(token: Option<&str>, headers: &HeaderMap) -> bool {
    configured_auth_token().is_some_and(|expected| {
        token.is_some_and(|token| {
            crate::auth_sessions::timing_safe_equal(expected.as_bytes(), token.as_bytes())
        }) && crate::http_security::request_host_is_loopback(headers)
            && loopback_host(std::env::var("SYNARA_HOST").ok().as_deref())
            && std::env::var("SYNARA_PUBLIC_URL")
                .ok()
                .is_none_or(|value| value.trim().is_empty())
    })
}

fn is_session_cookie_variant(name: &str) -> bool {
    name == "synara_session"
        || name
            .strip_prefix("synara_session_")
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
            })
}

fn has_session_cookie(cookie_header: &str) -> bool {
    cookie_header.split(';').any(|part| {
        let Some((name, value)) = part.trim().split_once('=') else {
            return false;
        };
        is_session_cookie_variant(name.trim()) && !value.trim().is_empty()
    })
}

fn headers_have_session_cookie(headers: &HeaderMap) -> bool {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(has_session_cookie)
}

/// Upstream `authenticateRpcWebSocketUpgrade` explicit-credential test:
/// presence of `wsToken`, a truthy Authorization header, or any non-empty
/// `synara_session` / `synara_session_<digits>` cookie suppresses implicit
/// loopback trust.
fn explicit_websocket_credential(headers: &HeaderMap, has_ws_token_param: bool) -> bool {
    has_ws_token_param
        || headers
            .get_all(axum::http::header::AUTHORIZATION)
            .iter()
            .any(|value| !value.is_empty())
        || headers_have_session_cookie(headers)
}

fn rpc_upgrade_route_is_local(
    remote_billing_enforced: bool,
    explicit_credential: bool,
    trusted_local_legacy_token: bool,
    implicit_loopback_local: bool,
) -> bool {
    // The local desktop retains its private-token authority even with a stale
    // browser cookie once remote billing is enforced.
    if remote_billing_enforced && trusted_local_legacy_token {
        return true;
    }
    // An explicit client credential must retain its role on an otherwise
    // accountless loopback server; never promote it to local trust.
    if explicit_credential {
        return false;
    }
    if !remote_billing_enforced && (implicit_loopback_local || trusted_local_legacy_token) {
        return true;
    }
    false
}

fn decide_with_billing_policy(decide: impl Fn(bool) -> bool) -> bool {
    if decide(true) == decide(false) {
        return decide(crate::remote_sessions::remote_billing_enforced());
    }
    crate::remote_sessions::prepare_billing_policy();
    decide(crate::remote_sessions::remote_billing_enforced())
}

fn rpc_upgrade_is_local(
    headers: &HeaderMap,
    legacy_token: Option<&str>,
    has_ws_token_param: bool,
) -> bool {
    let explicit_credential = explicit_websocket_credential(headers, has_ws_token_param);
    let trusted_legacy = trusted_local_legacy_token(legacy_token, headers);
    let implicit_loopback_local =
        !websocket_auth_required() && crate::http_security::request_host_is_loopback(headers);
    decide_with_billing_policy(|remote_billing_enforced| {
        rpc_upgrade_route_is_local(
            remote_billing_enforced,
            explicit_credential,
            trusted_legacy,
            implicit_loopback_local,
        )
    })
}

/// Owner admission for the remote-host pivot. This intentionally mirrors the
/// local trust split of the main `/ws` upgrade: authless loopback stays local,
/// the private legacy token stays local, but every explicit browser credential
/// must verify and client-role sessions may not pivot to another machine.
pub(crate) fn remote_owner_authorized(
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<(), axum::http::StatusCode> {
    let legacy_token = query_value(uri, "token");
    let ws_ticket = query_value(uri, "wsToken");
    if rpc_upgrade_is_local(headers, legacy_token.as_deref(), ws_ticket.is_some()) {
        return Ok(());
    }
    let session = match crate::auth_http::authenticate_websocket_upgrade(
        headers,
        ws_ticket.as_deref(),
    ) {
        Ok(session) => session,
        Err(_) => return Err(axum::http::StatusCode::UNAUTHORIZED),
    };
    if session.role != "owner" {
        return Err(axum::http::StatusCode::FORBIDDEN);
    }
    Ok(())
}

/// Feature RPC and frame sockets share upstream's upgrade admission: trusted
/// origin first, then either local loopback trust, the private legacy token,
/// or an explicit authenticated session/ticket. Bootstrap negotiation uses the
/// same boundary because it is served by the same privileged RPC relay.
fn reject_untrusted_websocket_origin(headers: &HeaderMap) -> bool {
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(headers);
    let raw_origin = headers.get("origin").and_then(|value| value.to_str().ok());
    crate::native_ws::should_reject_untrusted_request_origin(raw_origin, &request_origin, cfg)
}

fn websocket_auth_not_required_response(status: axum::http::StatusCode) -> Response {
    (
        status,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        "Unauthorized",
    )
        .into_response()
}

fn websocket_upgrade_refusal_response(status: StatusCode) -> Response {
    if status == StatusCode::SERVICE_UNAVAILABLE {
        return (
            status,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            axum::Json(serde_json::json!({
                "error": crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE,
            })),
        )
            .into_response();
    }
    websocket_auth_not_required_response(status)
}

fn authenticate_rpc_websocket_upgrade(
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<Option<crate::auth_http::AuthenticatedSession>, Response> {
    let ws_ticket = query_value(uri, "wsToken");
    let legacy_token = query_value(uri, "token");
    if rpc_upgrade_is_local(headers, legacy_token.as_deref(), ws_ticket.is_some()) {
        return Ok(None);
    }
    match crate::auth_http::authenticate_websocket_upgrade(headers, ws_ticket.as_deref()) {
        Ok(session) => Ok(Some(session)),
        Err(response) => Err(response),
    }
}

#[derive(Default)]
struct SocketRemoteAdmission {
    registration: Option<crate::remote_sessions::LegacyConnectionRegistration>,
    close_rx: Option<tokio::sync::watch::Receiver<()>>,
}

/// Mirrors upstream `runWithRemoteAdmission` for an authenticated socket: local
/// issuance and a bound remote-device principal keep their ordinary connection,
/// while every other non-local session registers a legacy connection whose
/// close callback ends the socket on admission loss.
fn admit_authenticated_socket(
    session: Option<&crate::auth_http::AuthenticatedSession>,
    exempt_remote_device: bool,
) -> Result<SocketRemoteAdmission, Response> {
    let Some(session) = session else {
        return Ok(SocketRemoteAdmission::default());
    };
    if session.access_origin.as_deref() == Some("local") {
        return Ok(SocketRemoteAdmission::default());
    }
    if exempt_remote_device {
        let principal = crate::remote_attachment_session::attachment_principal_for_session(
            &session.session_id,
        );
        if principal.owner_id().starts_with("remote-device:") {
            if !crate::remote_sessions::can_admit_remote_session() {
                return Err(websocket_upgrade_refusal_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                ));
            }
            return Ok(SocketRemoteAdmission::default());
        }
    }
    let (close_tx, close_rx) = tokio::sync::watch::channel(());
    let registration = crate::remote_sessions::admit_legacy_connection(move || {
        let _ = close_tx.send(());
    });
    match registration {
        Some(registration) => Ok(SocketRemoteAdmission {
            registration: Some(registration),
            close_rx: Some(close_rx),
        }),
        None => Err(websocket_upgrade_refusal_response(
            StatusCode::SERVICE_UNAVAILABLE,
        )),
    }
}

fn authenticated_websocket_path(path: &str) -> bool {
    path == "/ws"
        || path == "/ws/bootstrap"
        || path == "/ws/device-frames"
        || path == "/ws/computer-frames"
}

async fn remote_negotiate(
    axum::extract::Path(host_id): axum::extract::Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(&headers);
    let raw_origin = headers.get("origin").and_then(|value| value.to_str().ok());
    let no_store = [(axum::http::header::CACHE_CONTROL, "no-store")];
    if crate::native_ws::should_reject_untrusted_request_origin(raw_origin, &request_origin, cfg) {
        return (axum::http::StatusCode::FORBIDDEN, no_store, "Forbidden").into_response();
    }
    if let Err(status) = remote_owner_authorized(&headers, &uri) {
        return (status, no_store, "Unauthorized").into_response();
    }
    if crate::remote_connections::desired(&host_id).is_none() {
        return (
            axum::http::StatusCode::NOT_FOUND,
            no_store,
            "No open connection to that host",
        )
            .into_response();
    }
    let query = uri.query().unwrap_or_default();
    let mut epoch = None;
    let mut min_revision = None;
    let mut max_revision = None;
    let mut client_build = None;
    let mut required = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, raw) = pair.split_once('=').unwrap_or((pair, ""));
        let value = urlencoding_decode(raw);
        let integer = (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| value.parse::<i64>().ok())
            .flatten();
        match key {
            "x-synara-protocol-epoch" => epoch = integer,
            "x-synara-protocol-min-revision" => min_revision = integer,
            "x-synara-protocol-max-revision" => max_revision = integer,
            "x-synara-client-build" => client_build = (!value.trim().is_empty()).then_some(value),
            "x-synara-required-capability" => required.push(value),
            _ => {}
        }
    }
    let valid = epoch.is_some()
        && min_revision.is_some()
        && max_revision.is_some()
        && client_build.is_some();
    if !valid {
        let error = crate::native_ws::error_body(
            "WebSocket negotiation parameters are missing or invalid.",
            "WS_NEGOTIATION_REQUIRED",
            "reload",
        );
        return (
            axum::http::StatusCode::UPGRADE_REQUIRED,
            no_store,
            axum::Json(error),
        )
            .into_response();
    }
    let client = json!({
        "protocolEpoch": epoch.unwrap_or_default(),
        "minRevision": min_revision.unwrap_or_default(),
        "maxRevision": max_revision.unwrap_or_default(),
        "clientBuild": client_build.unwrap_or_default(),
        "requiredCapabilities": required,
    });
    let host_for_worker = host_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::remote_connections::prepare_blocking(&host_for_worker, client)
    })
    .await;
    match result {
        Ok(Ok(value)) => (axum::http::StatusCode::OK, no_store, axum::Json(value)).into_response(),
        Ok(Err(error)) if error.starts_with("Remote connection requires attention:") => {
            let state = crate::remote_connections::state(&host_id);
            (
                axum::http::StatusCode::CONFLICT,
                no_store,
                axum::Json(json!({
                    "code":"REMOTE_CONNECTION_REQUIRES_ATTENTION",
                    "state":state,
                })),
            )
                .into_response()
        }
        _ => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            no_store,
            "Remote host unavailable",
        )
            .into_response(),
    }
}

async fn remote_renderer_upgrade(
    ws: WebSocketUpgrade,
    axum::extract::Path(host_id): axum::extract::Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(&headers);
    let raw_origin = headers.get("origin").and_then(|value| value.to_str().ok());
    if crate::native_ws::should_reject_untrusted_request_origin(raw_origin, &request_origin, cfg) {
        return (axum::http::StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    if let Err(status) = remote_owner_authorized(&headers, &uri) {
        return (status, "Unauthorized").into_response();
    }
    let query = uri.query().unwrap_or_default();
    let mut attachment_id = None;
    let mut server_instance = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, raw) = pair.split_once('=').unwrap_or((pair, ""));
        let value = urlencoding_decode(raw);
        match key {
            "remoteAttachment" => attachment_id = Some(value),
            "x-synara-server-instance" => server_instance = Some(value),
            _ => {}
        }
    }
    let (Some(attachment_id), Some(server_instance)) = (attachment_id, server_instance) else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            "Remote stream negotiation expired",
        )
            .into_response();
    };
    if !crate::remote_connections::attachment_valid(
        &host_id,
        &attachment_id,
        Some(&server_instance),
    ) {
        return (
            axum::http::StatusCode::NOT_FOUND,
            "Remote stream negotiation expired",
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| async move {
        let _ = crate::remote_connections::attach(
            &host_id,
            &attachment_id,
            Some(&server_instance),
            socket,
        )
        .await;
    })
}

async fn device_frames_upgrade(
    State(original): State<AppState>,
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if reject_untrusted_websocket_origin(&headers) {
        return (axum::http::StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    if false {
        return upgrade(State(original), ws, uri, headers, false).await;
    }
    let authenticated_session = match authenticate_rpc_websocket_upgrade(&headers, &uri) {
        Ok(session) => session,
        Err(response) => return response,
    };
    let admission = match admit_authenticated_socket(authenticated_session.as_ref(), false) {
        Ok(admission) => admission,
        Err(response) => return response,
    };
    let params: std::collections::HashMap<String, String> = uri
        .query()
        .map(|q| {
            q.split('&')
                .filter_map(|pair| {
                    let mut parts = pair.splitn(2, '=');
                    Some((
                        parts.next()?.to_string(),
                        parts.next().unwrap_or("").to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let SocketRemoteAdmission {
        registration,
        close_rx,
    } = admission;
    crate::device_stream::upgrade(ws, axum::extract::Query(params), close_rx, registration).await
}

async fn computer_frames_upgrade(
    State(original): State<AppState>,
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if reject_untrusted_websocket_origin(&headers) {
        return (axum::http::StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    if false {
        return upgrade(State(original), ws, uri, headers, false).await;
    }
    let authenticated_session = match authenticate_rpc_websocket_upgrade(&headers, &uri) {
        Ok(session) => session,
        Err(response) => return response,
    };
    let admission = match admit_authenticated_socket(authenticated_session.as_ref(), false) {
        Ok(admission) => admission,
        Err(response) => return response,
    };
    let params: std::collections::HashMap<String, String> = uri
        .query()
        .map(|q| {
            q.split('&')
                .filter_map(|pair| {
                    let mut parts = pair.splitn(2, '=');
                    Some((
                        parts.next()?.to_string(),
                        parts.next().unwrap_or("").to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let SocketRemoteAdmission {
        registration,
        close_rx,
    } = admission;
    crate::computer_frames::upgrade(ws, axum::extract::Query(params), close_rx, registration).await
}

fn compatibility_error_body(action: &str, message: &str, code: &str) -> serde_json::Value {
    json!({
        "_tag": "WsCompatibilityError",
        "message": message,
        "code": code,
        "retryable": false,
        "action": action,
        "serverBuild": crate::native_ws::SERVER_BUILD,
        "protocolEpoch": crate::native_ws::PROTOCOL_EPOCH,
        "minRevision": crate::native_ws::MIN_REVISION,
        "maxRevision": crate::native_ws::MAX_REVISION,
    })
}

fn compatibility_refusal(uri: &Uri) -> Option<Response> {
    let params: std::collections::HashMap<String, String> = uri
        .query()
        .map(|query| qstring_pairs(query).into_iter().collect())
        .unwrap_or_default();
    let epoch = params
        .get("x-synara-protocol-epoch")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(-1);
    let revision = params
        .get("x-synara-protocol-revision")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(-1);
    let client_build = params
        .get("x-synara-client-build")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let expected_instance = params
        .get("x-synara-server-instance")
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let (action, message, code) = if epoch != crate::native_ws::PROTOCOL_EPOCH {
        (
            "reload",
            "Feature RPC rejected before compatible WebSocket protocol negotiation.",
            "WS_NEGOTIATION_REQUIRED",
        )
    } else if revision < crate::native_ws::MIN_REVISION || revision > crate::native_ws::MAX_REVISION
    {
        if revision < crate::native_ws::MIN_REVISION {
            (
                "update-client",
                "Feature RPC rejected because its negotiated protocol revision is unsupported.",
                "WS_PROTOCOL_INCOMPATIBLE",
            )
        } else {
            (
                "update-server",
                "Feature RPC rejected because its negotiated protocol revision is unsupported.",
                "WS_PROTOCOL_INCOMPATIBLE",
            )
        }
    } else if client_build.is_empty() {
        (
            "reload",
            "Feature RPC rejected because the client build identity is missing.",
            "WS_NEGOTIATION_REQUIRED",
        )
    } else if expected_instance != crate::native_ws::server_instance_id() {
        (
            "reload",
            "The Synara server restarted during WebSocket negotiation. Reload to reconnect to the new server generation.",
            "WS_SERVER_GENERATION_CHANGED",
        )
    } else {
        return None;
    };
    let body = compatibility_error_body(action, message, code).to_string();
    Some(
        Response::builder()
            .status(axum::http::StatusCode::UPGRADE_REQUIRED)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::CACHE_CONTROL, "no-store")
            .body(axum::body::Body::from(body))
            .expect("compatibility refusal"),
    )
}

fn qstring_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = urlencoding_decode(parts.next()?);
            let value = urlencoding_decode(parts.next().unwrap_or(""));
            Some((key, value))
        })
        .collect()
}

pub(crate) fn urlencoding_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = |byte: u8| -> Option<u8> {
                match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn wait_for_close_signal(mut signal: tokio::sync::watch::Receiver<()>) {
    let _ = signal.changed().await;
}

async fn wait_for_close_signals(signals: Vec<tokio::sync::watch::Receiver<()>>) {
    let futures = signals
        .into_iter()
        .map(|signal| Box::pin(wait_for_close_signal(signal)));
    let _ = futures_util::future::select_all(futures).await;
}

async fn upgrade(
    State(original): State<AppState>,
    ws: WebSocketUpgrade,
    uri: Uri,
    headers: HeaderMap,
    intercept: bool,
) -> Response {
    if reject_untrusted_websocket_origin(&headers) {
        return (axum::http::StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    // `/ws` is the feature socket negotiated by `/ws/negotiate`; the legacy
    // bootstrap socket is itself the negotiation transport and stays exempt.
    // Frame sockets have their own query shape and are never compatibility-gated.
    if uri.path() == "/ws"
        && let Some(refusal) = compatibility_refusal(&uri)
    {
        return refusal;
    }
    let authenticated_session = if authenticated_websocket_path(uri.path()) {
        match authenticate_rpc_websocket_upgrade(&headers, &uri) {
            Ok(session) => session,
            Err(response) => return response,
        }
    } else {
        None
    };
    let admission = if uri.path() == "/ws" {
        match admit_authenticated_socket(authenticated_session.as_ref(), true) {
            Ok(admission) => admission,
            Err(response) => return response,
        }
    } else {
        SocketRemoteAdmission::default()
    };
    let connection_lease = authenticated_session.as_ref().map(|session| {
        crate::auth_connections::register_authenticated_connection(&session.session_id)
    });
    let connection_lease = match connection_lease {
        Some(Ok(lease)) => Some(lease),
        Some(Err(active)) => {
            return (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [(axum::http::header::RETRY_AFTER, "1")],
                axum::Json(json!({
                    "error": "Authenticated websocket connection capacity exceeded.",
                    "scope": "connections",
                    "active": active,
                    "limit": crate::auth_connections::MAX_AUTHENTICATED_CONNECTIONS_PER_SESSION,
                    "retryAfterSeconds": 1,
                })),
            )
                .into_response();
        }
        None => None,
    };
    ws.on_upgrade(move |socket| {
        let connection_lease = connection_lease;
        let SocketRemoteAdmission {
            registration,
            close_rx,
        } = admission;
        async move {
            let mut close_signals = Vec::new();
            if let Some(lease) = connection_lease.as_ref() {
                close_signals.push(lease.close_signal());
            }
            if let Some(close_rx) = close_rx {
                close_signals.push(close_rx);
            }
            let _connection_lease = connection_lease;
            let _registration = registration;
            if close_signals.is_empty() {
                relay(socket, original, uri, headers, intercept, authenticated_session).await;
            } else {
                tokio::select! {
                    _ = relay(socket, original, uri, headers, intercept, authenticated_session) => {}
                    _ = wait_for_close_signals(close_signals) => {}
                }
            }
        }
    })
}

fn owner_only_rpc(tag: &str, payload: &serde_json::Value) -> bool {
    tag.starts_with("mind.")
        || tag.starts_with("account.")
        || tag.starts_with("hosts.")
        || (tag == "server.updateSettings"
            && (payload.get("legacyProviders").is_some()
                || payload.get("legacyProviderInstances").is_some()))
        || (tag == "stats.getUsageAnalytics"
            && payload.get("scope").and_then(serde_json::Value::as_str) == Some("mac"))
}

fn strip_provider_account_identity(value: &mut serde_json::Value) {
    let Some(providers) = value
        .get_mut("providers")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for status in providers {
        if let Some(object) = status.as_object_mut() {
            object.remove("accountEmail");
            object.remove("accountOrganization");
        }
    }
}

/// `todo.*` requests served by the native store; the string check is a fast
/// prefilter so ordinary traffic still takes the relay path unparsed.
/// `Some(None)` marks a handled stream request (the reply is the chunk flow).
/// Crate-visible wrapper so the remote tunnel serving loop reuses the exact
/// native dispatch instead of duplicating three hundred lines of routing.
pub(crate) async fn intercept_todo_pub(
    text: &str,
    todos: &std::sync::Arc<crate::todo::TodoStore>,
    native_tx: &tokio::sync::mpsc::UnboundedSender<ClientMessage>,
    streams: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>,
    >,
    stream_namespace: &str,
    desktop_update_authority: Option<&str>,
    session_role: &str,
    attachment_principal: &crate::attachments_http::ManagedAttachmentPrincipal,
) -> Option<Option<ClientMessage>> {
    intercept_todo(
        text,
        todos,
        native_tx,
        streams,
        stream_namespace,
        desktop_update_authority,
        session_role,
        attachment_principal,
    )
    .await
}

fn automation_visible_definition_ids(
    snapshot: &serde_json::Value,
) -> std::collections::HashSet<String> {
    snapshot
        .get("definitions")
        .and_then(serde_json::Value::as_array)
        .map(|definitions| {
            definitions
                .iter()
                .filter_map(|definition| {
                    definition
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn automation_definition_visible(
    definition: &serde_json::Value,
    project_id: Option<&str>,
    include_archived: bool,
) -> bool {
    if let Some(project_id) = project_id
        && definition
            .get("projectId")
            .and_then(serde_json::Value::as_str)
            != Some(project_id)
    {
        return false;
    }
    if !include_archived
        && definition
            .get("archivedAt")
            .is_some_and(|archived_at| !archived_at.is_null())
    {
        return false;
    }
    true
}

fn automation_run_visible(
    run: &serde_json::Value,
    project_id: Option<&str>,
    visible_definition_ids: &std::collections::HashSet<String>,
) -> bool {
    if let Some(project_id) = project_id
        && run
            .get("projectId")
            .and_then(serde_json::Value::as_str)
            != Some(project_id)
    {
        return false;
    }
    run.get("automationId")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|automation_id| visible_definition_ids.contains(automation_id))
}

/// True when a refreshed snapshot differs from the previous one only
/// in definitions/runs whose changes were already forwarded as lifecycle events.
fn automation_snapshot_diff_is_pending_updates(
    previous: Option<&serde_json::Value>,
    current: &serde_json::Value,
    pending_definition_ids: &std::collections::HashSet<String>,
    pending_run_ids: &std::collections::HashSet<String>,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    if pending_definition_ids.is_empty() && pending_run_ids.is_empty() {
        return false;
    }
    let (Some(previous), Some(current)) = (previous.as_object(), current.as_object()) else {
        return false;
    };
    if previous.get("memories") != current.get("memories") {
        return false;
    }
    let visible_definitions = |snapshot: &serde_json::Map<String, serde_json::Value>| {
        let definitions = snapshot.get("definitions")?.as_array()?;
        Some(
            definitions
                .iter()
                .filter(|definition| {
                    definition
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(|id| !pending_definition_ids.contains(id))
                })
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    let visible_runs = |snapshot: &serde_json::Map<String, serde_json::Value>| {
        let runs = snapshot.get("runs")?.as_array()?;
        Some(
            runs.iter()
                .filter(|run| {
                    run.get("id")
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(|id| !pending_run_ids.contains(id))
                })
                .cloned()
                .collect::<Vec<_>>(),
        )
    };
    let (Some(previous_definitions), Some(current_definitions)) =
        (visible_definitions(previous), visible_definitions(current))
    else {
        return false;
    };
    if previous_definitions != current_definitions {
        return false;
    }
    let (Some(previous_runs), Some(current_runs)) =
        (visible_runs(previous), visible_runs(current))
    else {
        return false;
    };
    previous_runs == current_runs
}

#[allow(dead_code)]
fn automation_snapshot_diff_is_pending_definitions(
    previous: Option<&serde_json::Value>,
    current: &serde_json::Value,
    pending_definition_ids: &std::collections::HashSet<String>,
) -> bool {
    automation_snapshot_diff_is_pending_updates(
        previous,
        current,
        pending_definition_ids,
        &std::collections::HashSet::new(),
    )
}

type AutoGateDownloadJob =
    tokio::sync::oneshot::Sender<Result<serde_json::Value, crate::todo::WsErr>>;

fn auto_gate_download_worker() -> &'static std::sync::mpsc::Sender<AutoGateDownloadJob> {
    static WORKER: std::sync::OnceLock<std::sync::mpsc::Sender<AutoGateDownloadJob>> =
        std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<AutoGateDownloadJob>();
        std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                if job.is_closed() {
                    continue;
                }
                let _ = job.send(crate::auto_gate::download_and_status());
            }
        });
        tx
    })
}

async fn intercept_todo(
    text: &str,
    todos: &std::sync::Arc<crate::todo::TodoStore>,
    native_tx: &tokio::sync::mpsc::UnboundedSender<ClientMessage>,
    streams: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>,
    >,
    stream_namespace: &str,
    desktop_update_authority: Option<&str>,
    session_role: &str,
    attachment_principal: &crate::attachments_http::ManagedAttachmentPrincipal,
) -> Option<Option<ClientMessage>> {
    if !text.contains("\"todo.")
        && !text.contains("\"mind.")
        && !text.contains("secretRequest.answer")
        && !text.contains("\"server.get")
        && !text.contains("\"shell.openInEditor\"")
        && !text.contains("\"git.")
        && !text.contains("\"editor.intelligence")
        && !text.contains("\"agentGateway.call")
        && !text.contains("\"filesystem.browse")
        && !text.contains("server.listWorktrees")
        && !text.contains("projects.listDirectories")
        && !text.contains("projects.discoverScripts")
        && !text.contains("projects.prewarmSearchIndex")
        && !text.contains("projects.searchEntries")
        && !text.contains("projects.searchLocalEntries")
        && !text.contains("projects.resolveWorkspaceFileReferences")
        && !text.contains("projects.resolveOutOfRootFileReference")
        && !text.contains("projects.readFile")
        && !text.contains("projects.writeFile")
        && !text.contains("projects.formatText")
        && !text.contains("projects.formatFile")
        && !text.contains("projects.searchContent")
        && !text.contains("projects.createLocalFilePreviewGrant")
        && !text.contains("projects.listDevServers")
        && !text.contains("projects.runDevServer")
        && !text.contains("projects.stopDevServer")
        && !text.contains("projects.subscribeDevServerEvents")
        && !text.contains("projects.subscribeFileChange")
        && !text.contains("projects.provisionFromGitHub")
        && !text.contains("server.generateAutomationIntent")
        && !text.contains("server.generateComposerPrediction")
        && !text.contains("server.generateThreadRecap")
        && !text.contains("server.generateThreadTitle")
        && !text.contains("server.generateBranchName")
        && !text.contains("server.consumeCodexResetCredit")
        && !text.contains("server.listProviderUsage")
        && !text.contains("server.getProviderUsageSnapshot")
        && !text.contains("server.upsertKeybinding")
        && !text.contains("server.editKeybindings")
        && !text.contains("server.listLocalServers")
        && !text.contains("server.stopLocalServer")
        && !text.contains("server.getDiagnostics")
        && !text.contains("server.desktopUpdateStatus")
        && !text.contains("server.desktopUpdate")
        && !text.contains("server.getConfig")
        && !text.contains("server.getSettings")
        && !text.contains("server.updateSettings")
        && !text.contains("server.getAutoGateStatus")
        && !text.contains("server.downloadAutoGateModel")
        && !text.contains("server.subscribeSettings")
        && !text.contains("server.subscribeConfig")
        && !text.contains("server.subscribeProviderStatuses")
        && !text.contains("server.subscribeLifecycle")
        && !text.contains("server.subscribeKeepAwake")
        && !text.contains("stats.")
        && !text.contains("terminal.")
        && !text.contains("orchestration.")
        && !text.contains("githubInbox.")
        && !text.contains("pullRequests.")
        && !text.contains("automation.")
        && !text.contains("studio.")
        && !text.contains("projectAgent.")
        && !text.contains("bots.")
        && !text.contains("provider.")
        && !text.contains("computer.")
        && !text.contains("account.")
        && !text.contains("hosts.")
        && !text.contains("device.")
        && !text.contains("editor.")
        && !text.contains("ExternalMcp")
        && !text.contains("server.readThreadDiagnostics")
        && !text.contains("server.listMcp")
        && !text.contains("server.getMcp")
        && !text.contains("server.connectMcp")
        && !text.contains("server.completeMcp")
        && !text.contains("server.disconnectMcp")
        && !text.contains("server.resolveMcp")
        && !text.contains("server.transcribeVoice")
        && !text.contains("server.prewarmVoice")
        && !text.contains("server.refreshProviders")
        && !text.contains("server.updateProvider")
        && !text.contains("canvas.")
        && !text.contains("mods.")
    {
        return None;
    }
    let msg: serde_json::Value = serde_json::from_str(text).ok()?;
    if msg.get("_tag")?.as_str()? != "Request" {
        return None;
    }
    let tag = msg.get("tag")?.as_str()?;
    if !tag.starts_with("todo.")
        && tag != "server.getEnvironment"
        && tag != "server.getRuntimeStatus"
        && tag != "shell.openInEditor"
        && !crate::git_domain::handles(tag)
        && !crate::git_pr::handles(tag)
        && !crate::git_handoff::handles(tag)
        && tag != "filesystem.browse"
        && tag != "server.listWorktrees"
        && tag != "projects.listDirectories"
        && tag != "projects.discoverScripts"
        && tag != "projects.prewarmSearchIndex"
        && tag != "projects.searchEntries"
        && tag != "projects.searchLocalEntries"
        && tag != "projects.resolveWorkspaceFileReferences"
        && tag != "projects.resolveOutOfRootFileReference"
        && tag != "projects.readFile"
        && tag != "projects.writeFile"
        && tag != "projects.formatText"
        && tag != "projects.formatFile"
        && tag != "projects.searchContent"
        && tag != "projects.createLocalFilePreviewGrant"
        && tag != "projects.listDevServers"
        && tag != "projects.runDevServer"
        && tag != "projects.stopDevServer"
        && tag != "projects.subscribeDevServerEvents"
        && tag != "projects.subscribeFileChange"
        && !crate::projects_provision::handles(tag)
        && !crate::mcp_connectors::handles(tag)
        && !crate::provider_usage::handles(tag)
        && !crate::voice_transcription::handles(tag)
        && tag != "agentGateway.call"
        && !crate::textgen::handles(tag)
        && tag != "server.upsertKeybinding"
        && tag != "server.editKeybindings"
        && tag != "server.listLocalServers"
        && tag != "server.stopLocalServer"
        && tag != "server.getDiagnostics"
        && tag != "server.desktopUpdateStatus"
        && tag != "server.desktopUpdate"
        && tag != "server.getConfig"
        && tag != "server.getSettings"
        && tag != "server.updateSettings"
        && tag != "server.getAutoGateStatus"
        && tag != "server.downloadAutoGateModel"
        && tag != "server.subscribeSettings"
        && tag != "server.subscribeConfig"
        && tag != "server.subscribeProviderStatuses"
        && tag != "server.subscribeLifecycle"
        && tag != "server.subscribeKeepAwake"
        && tag != "orchestration.getSnapshot"
        && tag != "orchestration.getShellSnapshot"
        && tag != "orchestration.getThreadDetailSnapshot"
        && tag != "orchestration.searchThreads"
        && tag != "orchestration.subscribeShell"
        && tag != "orchestration.subscribeThread"
        && tag != "orchestration.subscribeDomainEvents"
        && tag != "secretRequest.answer"
        && !crate::design_canvas_rpc::handles(tag)
        && !crate::mods::handles(tag)
        && !tag.starts_with("mind.")
        && !crate::orchestration_reads::handles(tag)
        && !crate::orchestration_engine::handles(tag)
        && !crate::provider_cache::handles(tag)
        && !crate::skills_catalog::handles(tag)
        && !crate::project_imports::handles(tag)
        && !crate::computer_audit::handles(tag)
        && !tag.starts_with("computer.")
        && !tag.starts_with("device.")
        && !crate::account::handles(tag)
        && !crate::hosts::handles(tag)
        && !crate::device::handles(tag)
        && !crate::editor::handles(tag)
        && !crate::editor_intelligence::handles(tag)
        && !crate::editor_debug::handles(tag)
        && !tag.starts_with("githubInbox.")
        && !crate::pull_requests::handles(tag)
        && !crate::automation::handles(tag)
        && tag != "automation.subscribe"
        && tag != "projectAgent.subscribe"
        && !crate::studio::handles(tag)
        && !crate::project_agent::handles(tag)
        && !crate::bots::handles(tag)
        && tag != "bots.subscribe"
        && !tag.starts_with("stats.")
        && !tag.starts_with("terminal.")
    {
        return None;
    }
    let request_id = msg
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::String(String::new()));
    let payload = msg
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if session_role != "owner" && owner_only_rpc(tag, &payload) {
        let reply = serde_json::json!({
            "_tag": "Exit", "requestId": request_id,
            "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
                "_tag": "WsRpcError",
                "message": "Owner authorization is required for this operation.",
                "code": null,
                "retryable": false
            }}]}
        });
        return Some(Some(ClientMessage::Text(reply.to_string().into())));
    }
    if crate::projects_provision::handles(tag) {
        // Upstream serves project provisioning as a stream: phase/clone-progress
        // chunks, a terminal `completed` chunk carrying the registration result,
        // then a null success Exit.
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let stream_key = rpc_id_key(&request_id);
        let cancellation_key = format!("{stream_namespace}:{stream_key}");
        let cancellation = crate::projects_provision::begin_stream_cancellation(&cancellation_key);
        let cancellation_key_for_task = cancellation_key.clone();
        let task = tokio::spawn(async move {
            let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
            let payload2 = payload.clone();
            let cancellation2 = cancellation.clone();
            let join = tokio::task::spawn_blocking(move || {
                let progress: crate::projects_provision::ProvisionProgress =
                    std::sync::Arc::new(std::sync::Mutex::new(move |event| {
                        let _ = ptx.send(event);
                    }));
                crate::projects_provision::handle_streaming(&payload2, progress, cancellation2)
            });
            let tx2 = tx.clone();
            let rid2 = rid.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(event) = prx.recv().await {
                    let chunk = serde_json::json!({
                        "_tag": "Chunk", "requestId": rid2, "values": [event],
                    });
                    if tx2
                        .send(ClientMessage::Text(chunk.to_string().into()))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let result = join.await;
            crate::projects_provision::end_stream_cancellation(&cancellation_key_for_task);
            let _ = forwarder.await;
            let reply = match result {
                Ok(Ok(())) => serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Success", "value": null},
                }),
                Ok(Err(e)) => serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": error_json(e)}]},
                }),
                Err(_) => serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": error_json(crate::todo::WsErr("GitHub project provisioning task panicked".to_string(), None))}]},
                }),
            };
            let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(stream_key, task);
        }
        return Some(None);
    }

    if crate::provider_usage::handles(tag) {
        // Live usage and reset redemption perform blocking HTTP or CLI work.
        // Keep the socket available for chat and concurrent reset requests.
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let tag_owned = tag.to_string();
        tokio::spawn(async move {
            let payload2 = payload.clone();
            let tag2 = tag_owned.clone();
            let outcome = match tokio::task::spawn_blocking(move || {
                crate::provider_usage::handle(&tag2, &payload2)
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(error) => Err(crate::todo::WsErr(
                    format!("provider usage task failed: {error}"),
                    Some("PROVIDER"),
                )),
            };
            let exit = match outcome {
                Ok(value) => serde_json::json!({"_tag": "Success", "value": value}),
                Err(error) => serde_json::json!({
                    "_tag": "Failure",
                    "cause": [{"_tag": "Fail", "error": error_json(error)}],
                }),
            };
            let reply = serde_json::json!({"_tag": "Exit", "requestId": rid, "exit": exit});
            let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
        });
        return Some(None);
    }
    let concurrent_claude_discovery = matches!(
        tag,
        "provider.listCommands" | "provider.listModels" | "provider.listAgents"
    ) && payload.get("provider").and_then(|v| v.as_str()) == Some("claudeAgent");
    let generation = matches!(tag, "server.generateThreadTitle" | "server.generateBranchName" | "server.generateAutomationIntent"
        | "server.generateComposerPrediction" | "orchestration.regenerateThreadTitle" | "git.summarizeDiff");
    let mate_request = crate::bots::handles(tag) && tag != "bots.subscribe";
    let owner = session_role == "owner";
    if concurrent_claude_discovery || tag == "orchestration.importThread" || generation
        || mate_request || crate::voice_transcription::handles(tag) || crate::mcp_connectors::handles(tag)
        || matches!(tag, "account.status" | "account.billingStatus" | "provider.listSkillsCatalog" | "stats.getUsageAnalytics")
    {
        // Provider discovery and session loads can block on a CLI. OpenCode
        // imports also use a blocking HTTP client outside the Tokio runtime.
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let tag_owned = tag.to_string();
        let principal = attachment_principal.clone();
        let stream_key = rpc_id_key(&request_id);
        let cancellation_key = format!("{stream_namespace}:{stream_key}");
        let cancellation = generation.then(|| crate::projects_provision::begin_stream_cancellation(&cancellation_key));
        let task = tokio::spawn(async move {
            let outcome = match tokio::task::spawn_blocking(move || {
                if generation {
                    let result = match tag_owned.as_str() {
                        "git.summarizeDiff" => crate::git_domain::summarize_diff(&payload, cancellation),
                        "orchestration.regenerateThreadTitle" => {
                            crate::orchestration_engine::regenerate_thread_title(&payload, cancellation)
                        }
                        _ => crate::textgen::handle_cancellable(&tag_owned, &payload, cancellation),
                    };
                    crate::projects_provision::end_stream_cancellation(&cancellation_key);
                    result
                } else if crate::mcp_connectors::handles(&tag_owned) {
                    let local = loopback_host(crate::native_ws::config().host());
                    crate::mcp_connectors::handle_ws(&tag_owned, &payload, owner, local)
                } else if mate_request {
                    crate::bots::handle(&tag_owned, &payload)
                } else if matches!(tag_owned.as_str(), "account.status" | "account.billingStatus") {
                    crate::account::handle(&tag_owned, &payload)
                } else if tag_owned == "provider.listSkillsCatalog" {
                    crate::skills_catalog::handle(&tag_owned, &payload)
                } else if tag_owned == "stats.getUsageAnalytics" {
                    crate::stats::handle(&tag_owned, &payload)
                } else if crate::voice_transcription::handles(&tag_owned) {
                    crate::voice_transcription::handle(&tag_owned, &payload)
                } else if concurrent_claude_discovery {
                    crate::provider_cache::handle(&tag_owned, &payload)
                } else {
                    crate::orchestration_engine::handle_with_principal(
                        &tag_owned, &payload, principal,
                    )
                }
            })
            .await
            {
                Ok(outcome) => outcome,
                Err(_) => {
                    // The worker may have committed before it stopped. A
                    // defect must not authorize deletion of the target thread.
                    let exit = serde_json::json!({
                        "_tag":"Failure", "cause":[{"_tag":"Die","defect":"Provider task stopped unexpectedly."}]
                    });
                    let reply = serde_json::json!({"_tag":"Exit","requestId":rid,"exit":exit});
                    let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
                    return;
                }
            };
            let exit = match outcome {
                Ok(value) => serde_json::json!({"_tag": "Success", "value": value}),
                Err(error) => serde_json::json!({
                    "_tag": "Failure",
                    "cause": [{"_tag": "Fail", "error": error_json(error)}],
                }),
            };
            let reply = serde_json::json!({"_tag": "Exit", "requestId": rid, "exit": exit});
            let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
        });
        if generation && let Ok(mut map) = streams.lock() {
            map.retain(|_, handle| !handle.is_finished());
            map.insert(stream_key, task);
        }
        return Some(None);
    }
    if tag == "git.createDetachedWorktree" {
        // Same streaming shape as runStackedAction: phase progress chunks, the
        // terminal `completed` event carries the worktree result.
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let (ptx, mut prx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
            let payload3 = payload.clone();
            let join = tokio::task::spawn_blocking(move || {
                let mut forward = move |event: serde_json::Value| {
                    let _ = ptx.send(event);
                };
                let cwd = payload3
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                crate::git_pr::create_detached_worktree_streaming(&cwd, &payload3, &mut forward)
            });
            let tx2 = tx.clone();
            let rid2 = rid.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(event) = prx.recv().await {
                    let chunk = serde_json::json!({
                        "_tag": "Chunk", "requestId": rid2, "values": [event],
                    });
                    if tx2
                        .send(ClientMessage::Text(chunk.to_string().into()))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let result = join.await;
            let _ = forwarder.await;
            let reply = match result {
                Ok(Ok(_value)) => serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Success", "value": null},
                }),
                Ok(Err(e)) => serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": error_json(e)}]},
                }),
                Err(_) => serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": error_json(crate::todo::WsErr("worktree setup task panicked".to_string(), None))}]},
                }),
            };
            let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }

    if tag == "git.runStackedAction" {
        // Upstream serves this RPC as a stream of GitActionProgressEvent chunks
        // through a keyed action registry: a client that reconnects and resumes
        // attaches to the in-flight or completed action instead of duplicating
        // the mutation. The pipeline runs detached in spawn_blocking; progress
        // events flow through the registry into Chunk frames on this socket.
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let payload2 = payload.clone();
        let task = tokio::spawn(async move {
            let action_id = payload2
                .get("actionId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let fp = crate::git_action_registry::fingerprint(&payload2);
            let resume = payload2
                .get("resume")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            use crate::git_action_registry::Attach;
            let fail_exit = |message: &str| {
                serde_json::json!({
                    "_tag": "Exit", "requestId": rid,
                    "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
                        "_tag": "WsRpcError", "message": message, "code": null, "retryable": false,
                    }}]},
                })
            };
            let (history, mut rx) = match crate::git_action_registry::attach(
                &action_id, &fp, resume,
            ) {
                Attach::New { rx } => {
                    // Spawn the mutation itself; it publishes every progress
                    // event into the registry, which fans out to subscribers.
                    let payload3 = payload2.clone();
                    let aid = action_id.clone();
                    tokio::task::spawn_blocking(move || {
                        let aid2 = aid.clone();
                        let mut forward = move |event: serde_json::Value| {
                            crate::git_action_registry::publish(&aid2, &event);
                        };
                        let cwd = payload3
                            .get("cwd")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let result = crate::git_pr::run_stacked_action_streaming(
                            &cwd,
                            &payload3,
                            &mut forward,
                        );
                        if let Err(e) = &result {
                            crate::git_action_registry::publish(
                                &aid,
                                &serde_json::json!({
                                    "kind": "action_failed", "phase": null, "message": e.0,
                                }),
                            );
                            crate::git_action_registry::finish(&aid, Err(e.0.clone()));
                        } else {
                            crate::git_action_registry::finish(&aid, Ok(()));
                        }
                    });
                    (Vec::new(), rx)
                }
                Attach::Existing {
                    events,
                    outcome: _,
                    subscriber,
                } => match subscriber {
                    Some(rx) => (events, rx),
                    None => (events, {
                        // Completed action: an empty closed receiver — the
                        // terminal event is already inside the replayed history.
                        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
                        rx
                    }),
                },
                Attach::Mismatch => {
                    let _ = tx.send(ClientMessage::Text(
                        fail_exit("Git action ID was reused with different inputs.")
                            .to_string()
                            .into(),
                    ));
                    return;
                }
                Attach::ResumeMissing => {
                    let _ = tx.send(ClientMessage::Text(
                        fail_exit(
                            "The Git action result is unavailable. The server may have restarted or the request may not have arrived. Check the repository status before trying again.",
                        )
                        .to_string()
                        .into(),
                    ));
                    return;
                }
            };
            // Replay the recorded history, then forward live events. The
            // terminal action_finished/action_failed event produces the Exit.
            let mut replay = history.into_iter();
            let mut pending: Vec<serde_json::Value> = replay.by_ref().collect();
            loop {
                let event = if !pending.is_empty() {
                    pending.remove(0)
                } else {
                    match rx.recv().await {
                        Some(event) => event,
                        None => break,
                    }
                };
                let kind = event.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                let terminal = kind == "action_finished" || kind == "action_failed";
                let fail_message = if kind == "action_failed" {
                    event
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Git action failed.")
                        .to_string()
                } else {
                    String::new()
                };
                let chunk = serde_json::json!({
                    "_tag": "Chunk", "requestId": rid, "values": [event],
                });
                if tx
                    .send(ClientMessage::Text(chunk.to_string().into()))
                    .is_err()
                {
                    break;
                }
                if terminal {
                    let reply = if kind == "action_finished" {
                        serde_json::json!({
                            "_tag": "Exit", "requestId": rid,
                            "exit": {"_tag": "Success", "value": null},
                        })
                    } else {
                        serde_json::json!({
                            "_tag": "Exit", "requestId": rid,
                            "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
                                "_tag": "WsRpcError", "message": fail_message, "code": null, "retryable": false,
                            }}]},
                        })
                    };
                    let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
                    break;
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }

    if tag == "server.downloadAutoGateModel" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
            let queued = auto_gate_download_worker().send(completion_tx).is_ok();
            let result = if queued {
                completion_rx.await.map_err(|_| {
                    crate::todo::WsErr("auto gate download worker stopped".to_string(), None)
                })
            } else {
                Err(crate::todo::WsErr(
                    "auto gate download worker unavailable".to_string(),
                    None,
                ))
            };
            let exit = match result {
                Ok(Ok(value)) => serde_json::json!({"_tag": "Success", "value": value}),
                Ok(Err(e)) => serde_json::json!({
                    "_tag": "Failure",
                    "cause": [{"_tag": "Fail", "error": error_json(e)}],
                }),
                Err(e) => serde_json::json!({
                    "_tag": "Failure",
                    "cause": [{"_tag": "Fail", "error": error_json(e)}],
                }),
            };
            let reply = serde_json::json!({"_tag": "Exit", "requestId": rid, "exit": exit});
            let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }

    if tag == "device.subscribeEvents" {
        // Upstream answers `Stream.never` when no device engine can run: the
        // subscription stays open and silent, since an instantly-completing
        // stream makes the client treat the socket as a zombie and reconnect.
        let task = tokio::spawn(async move {
            std::future::pending::<()>().await;
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "projects.subscribeDevServerEvents" {
        let mut rx = crate::projects_devserver::subscribe();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let chunk = serde_json::json!({
                "_tag": "Chunk", "requestId": rid,
                "values": [crate::projects_devserver::current_snapshot()],
            });
            if tx
                .send(ClientMessage::Text(chunk.to_string().into()))
                .is_err()
            {
                return;
            }
            loop {
                let event = match rx.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Dropped live events are repaired by resending a fresh snapshot.
                        crate::projects_devserver::current_snapshot()
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                let chunk =
                    serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [event]});
                if tx
                    .send(ClientMessage::Text(chunk.to_string().into()))
                    .is_err()
                {
                    return;
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "projects.subscribeFileChange" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let cwd = payload
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(std::path::PathBuf::from);
        let rel = payload
            .get("relativePath")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let (Some(cwd), Some(rel)) = (cwd, rel) else {
            let exit = serde_json::json!({
                "_tag": "Failure",
                "cause": [{
                    "_tag": "Fail",
                    "error": error_json(crate::todo::WsErr(
                        "cwd and relativePath are required".to_string(),
                        Some("VALIDATION"),
                    )),
                }],
            });
            let reply = serde_json::json!({
                "_tag": "Exit", "requestId": request_id, "exit": exit,
            });
            return Some(Some(ClientMessage::Text(reply.to_string().into())));
        };
        let task = tokio::spawn(async move {
            let tx2 = tx.clone();
            let rid2 = rid.clone();
            let _ = crate::projects_devserver::poll_watch(cwd, rel, move |event| {
                let chunk = serde_json::json!({
                    "_tag": "Chunk", "requestId": rid2, "values": [event],
                });
                tx2.send(ClientMessage::Text(chunk.to_string().into()))
                    .is_ok()
            })
            .await;
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "computer.subscribeEvents" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let mut rx = crate::computer_native::action_events();
            let send = |tx: &tokio::sync::mpsc::UnboundedSender<ClientMessage>,
                        rid: &serde_json::Value,
                        ev: serde_json::Value|
             -> bool {
                let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [ev]});
                tx.send(ClientMessage::Text(chunk.to_string().into()))
                    .is_ok()
            };
            let mut last_sig = String::new();
            if let Ok(w) = crate::computer_native::windows_value() {
                last_sig = w.to_string();
                if !send(
                    &tx,
                    &rid,
                    serde_json::json!({"type": "computer.windows-changed", "windows": w}),
                ) {
                    return;
                }
            }
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(800));
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if let Ok(w) = crate::computer_native::windows_value() {
                            let sig = w.to_string();
                            if sig != last_sig {
                                last_sig = sig;
                                if !send(&tx, &rid, serde_json::json!({"type": "computer.windows-changed", "windows": w})) {
                                    return;
                                }
                            }
                        }
                    }
                    ev = rx.recv() => {
                        if let Ok(ev) = ev {
                            if !send(&tx, &rid, ev) {
                                return;
                            }
                        }
                    }
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "orchestration.subscribeShell" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            // The shell snapshot is rebuilt at most once per sequence change
            // process-wide and shared by every subscriber. Without this, each
            // StrictMode double-mount spawns overlapping pollers that each
            // rebuild the full multi-hundred-KB snapshot behind the single
            // sqlite writer lock — subscribers starve and the client resubscribes,
            // compounding the contention (the "Loading projects…" oscillation).
            let tap = std::env::var("SYNARA_TAP_NATIVE").is_ok();
            if tap {
                eprintln!("shell_stream: spawn for rid {rid}");
            }
            let mut last_sent_sequence = -1i64;
            let mut quiet_ticks: u64 = 0;
            loop {
                let notified = crate::orchestration_reads::domain_event_notify().notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let cached = crate::orchestration_snapshot::shell_snapshot_cached();
                let mut sequence_changed = false;
                match cached {
                    Ok(Some((sequence, snapshot_json))) => {
                        if sequence != last_sent_sequence {
                            sequence_changed = true;
                            last_sent_sequence = sequence;
                            let chunk = format!(
                                "{{\"_tag\":\"Chunk\",\"requestId\":{},\"values\":[{{\"kind\":\"snapshot\",\"snapshot\":{}}}]}}",
                                rid, snapshot_json
                            );
                            if tx.send(ClientMessage::Text(chunk.into())).is_err() {
                                if tap {
                                    eprintln!("shell_stream: send failed for rid {rid}, exiting");
                                }
                                return;
                            }
                            if tap {
                                eprintln!("shell_stream: sent snapshot seq {sequence} to rid {rid}");
                            }
                        }
                    }
                    Ok(None) => {
                        if tap && last_sent_sequence < 0 {
                            eprintln!("shell_stream: cache empty for rid {rid}");
                        }
                    }
                    Err(e) => {
                        let reply = serde_json::json!({
                            "_tag": "Exit", "requestId": rid,
                            "exit": {
                                "_tag": "Failure",
                                "cause": [{"_tag": "Fail", "error": error_json(e)}],
                            },
                        });
                        let _ = tx.send(ClientMessage::Text(reply.to_string().into()));
                        return;
                    }
                }
                if sequence_changed {
                    quiet_ticks = 0;
                    continue;
                } else {
                    quiet_ticks = (quiet_ticks + 1).min(5);
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(std::time::Duration::from_millis(400 + quiet_ticks * 400)) => {}
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "orchestration.subscribeThread" {
        let thread_id = payload
            .get("threadId")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let Some(thread_id) = thread_id else {
            let exit = serde_json::json!({
                "_tag": "Failure",
                "cause": [{
                    "_tag": "Fail",
                    "error": error_json(crate::todo::WsErr(
                        "threadId is required".to_string(),
                        Some("VALIDATION"),
                    )),
                }],
            });
            let reply = serde_json::json!({
                "_tag": "Exit", "requestId": request_id, "exit": exit,
            });
            return Some(Some(ClientMessage::Text(reply.to_string().into())));
        };
        let after_seq = payload.get("afterSequence").and_then(|v| v.as_i64());
        let batch_replay = payload
            .get("batchReplay")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            fn send(
                tx: &tokio::sync::mpsc::UnboundedSender<ClientMessage>,
                chunk: serde_json::Value,
            ) -> bool {
                tx.send(ClientMessage::Text(chunk.to_string().into()))
                    .is_ok()
            }
            let mut last_seen: i64 = 0;
            if let Some(after) = after_seq {
                // Cursor resume: replay the gap instead of a full snapshot.
                match crate::orchestration_reads::thread_events_after(&thread_id, after) {
                    Ok(events) => {
                        last_seen = events.last().map(|(s, _)| *s).unwrap_or(after);
                        if batch_replay {
                            let items: Vec<serde_json::Value> =
                                events.into_iter().map(|(_, e)| e).collect();
                            let chunk = serde_json::json!({
                                "_tag": "Chunk", "requestId": rid,
                                "values": [{"kind": "replay", "events": items}],
                            });
                            if !send(&tx, chunk) {
                                return;
                            }
                        } else {
                            for (_, event) in events {
                                let chunk = serde_json::json!({
                                    "_tag": "Chunk", "requestId": rid,
                                    "values": [{"kind": "event", "event": event}],
                                });
                                if !send(&tx, chunk) {
                                    return;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        last_seen = after;
                    }
                }
            } else {
                // Snapshot first, then live events past its sequence.
                // A missing thread yields no snapshot at all: emitting
                // `snapshot: null` violates the stream schema and the client
                // drops the whole socket as a protocol defect.
                match crate::orchestration_snapshot::get_thread_detail_snapshot(
                    &serde_json::json!({"threadId": thread_id}),
                ) {
                    Ok(snapshot) => {
                        if !snapshot.is_null() {
                            last_seen = snapshot
                                .get("snapshotSequence")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(0);
                            let chunk = serde_json::json!({
                                "_tag": "Chunk", "requestId": rid,
                                "values": [{"kind": "snapshot", "snapshot": snapshot}],
                            });
                            if !send(&tx, chunk) {
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let reply = serde_json::json!({
                            "_tag": "Exit", "requestId": rid,
                            "exit": {
                                "_tag": "Failure",
                                "cause": [{"_tag": "Fail", "error": error_json(e)}],
                            },
                        });
                        let _ = send(&tx, reply);
                        return;
                    }
                }
            }
            let mut quiet_ticks: u64 = 0;
            loop {
                let notified = crate::orchestration_reads::domain_event_notify().notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match crate::orchestration_reads::thread_events_after(&thread_id, last_seen) {
                    Ok(events) => {
                        let mut any = false;
                        for (seq, event) in events {
                            any = true;
                            last_seen = last_seen.max(seq);
                            let chunk = serde_json::json!({
                                "_tag": "Chunk", "requestId": rid,
                                "values": [{"kind": "event", "event": event}],
                            });
                            if !send(&tx, chunk) {
                                return;
                            }
                        }
                        if any {
                            quiet_ticks = 0;
                            continue;
                        } else {
                            quiet_ticks = (quiet_ticks + 1).min(4);
                        }
                    }
                    Err(_) => {}
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(std::time::Duration::from_millis(1000 + quiet_ticks * 500)) => {}
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "orchestration.subscribeDomainEvents" {
        let mut last_seen = payload
            .get("afterSequence")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            loop {
                let notified = crate::orchestration_reads::domain_event_notify().notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let mut any = false;
                match crate::orchestration_reads::domain_events_after(last_seen) {
                    Ok(events) => {
                        for (seq, event) in events {
                            any = true;
                            last_seen = last_seen.max(seq);
                            let chunk = serde_json::json!({
                                "_tag": "Chunk", "requestId": rid,
                                "values": [event],
                            });
                            if tx
                                .send(ClientMessage::Text(chunk.to_string().into()))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(_) => {}
                }
                if any {
                    continue;
                }
                tokio::select! {
                    _ = &mut notified => {}
                    _ = tokio::time::sleep(std::time::Duration::from_millis(1200)) => {}
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "automation.subscribe" {
        let project_id = payload
            .get("projectId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let include_archived = payload
            .get("includeArchived")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut events = crate::automation::subscribe_events();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            fn send_event(
                tx: &tokio::sync::mpsc::UnboundedSender<ClientMessage>,
                rid: &serde_json::Value,
                event: &serde_json::Value,
            ) -> bool {
                let chunk = serde_json::json!({
                    "_tag": "Chunk", "requestId": rid,
                    "values": [event.clone()],
                });
                tx.send(ClientMessage::Text(chunk.to_string().into()))
                    .is_ok()
            }

            let mut last_snapshot: Option<serde_json::Value> = None;
            let mut visible_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut pending_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut pending_run_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            loop {
                match crate::automation::snapshot_event(project_id.as_deref(), include_archived) {
                    Ok(snapshot) => {
                        visible_ids = automation_visible_definition_ids(&snapshot);
                        if !send_event(&tx, &rid, &snapshot) {
                            return;
                        }
                        last_snapshot = Some(snapshot);
                        break;
                    }
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    }
                }
            }

            loop {
                tokio::select! {
                    biased;
                    event = events.recv() => {
                        match event {
                            Ok(event) => {
                                let kind = event
                                    .get("type")
                                    .and_then(serde_json::Value::as_str);
                                let mut forward = true;
                                match kind {
                                    Some("definition-upserted") => {
                                        if let Some(definition) = event.get("definition") {
                                            forward = automation_definition_visible(
                                                definition,
                                                project_id.as_deref(),
                                                include_archived,
                                            );
                                            if forward {
                                                if let Some(id) = definition
                                                    .get("id")
                                                    .and_then(serde_json::Value::as_str)
                                                {
                                                    visible_ids.insert(id.to_string());
                                                    let already_in_snapshot = last_snapshot
                                                        .as_ref()
                                                        .and_then(|snapshot| snapshot.get("definitions"))
                                                        .and_then(serde_json::Value::as_array)
                                                        .and_then(|definitions| {
                                                            definitions.iter().find(|candidate| {
                                                                candidate.get("id") == definition.get("id")
                                                            })
                                                        })
                                                        .is_some_and(|candidate| candidate == definition);
                                                    if !already_in_snapshot {
                                                        pending_ids.insert(id.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    Some("definition-deleted") => {
                                        let id = event
                                            .get("automationId")
                                            .and_then(serde_json::Value::as_str);
                                        if project_id.is_some() {
                                            forward = id.is_some_and(|id| visible_ids.contains(id));
                                        }
                                        if forward {
                                            if let Some(id) = id {
                                                let still_in_snapshot = last_snapshot
                                                    .as_ref()
                                                    .and_then(|snapshot| snapshot.get("definitions"))
                                                    .and_then(serde_json::Value::as_array)
                                                    .is_some_and(|definitions| {
                                                        definitions.iter().any(|candidate| {
                                                            candidate.get("id").and_then(serde_json::Value::as_str) == Some(id)
                                                        })
                                                    });
                                                if still_in_snapshot {
                                                    pending_ids.insert(id.to_string());
                                                }
                                                visible_ids.remove(id);
                                            }
                                        }
                                    }
                                    Some("run-upserted") => {
                                        if let Some(run) = event.get("run") {
                                            forward = automation_run_visible(
                                                run,
                                                project_id.as_deref(),
                                                &visible_ids,
                                            );
                                            if forward {
                                                if let Some(id) = run
                                                    .get("id")
                                                    .and_then(serde_json::Value::as_str)
                                                {
                                                    let already_in_snapshot = last_snapshot
                                                        .as_ref()
                                                        .and_then(|snapshot| snapshot.get("runs"))
                                                        .and_then(serde_json::Value::as_array)
                                                        .and_then(|runs| {
                                                            runs.iter().find(|candidate| {
                                                                candidate.get("id") == run.get("id")
                                                            })
                                                        })
                                                        .is_some_and(|candidate| candidate == run);
                                                    if !already_in_snapshot {
                                                        pending_run_ids.insert(id.to_string());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                                if forward && !send_event(&tx, &rid, &event) {
                                    return;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                if let Ok(snapshot) = crate::automation::snapshot_event(
                                    project_id.as_deref(),
                                    include_archived,
                                ) {
                                    last_snapshot = Some(snapshot.clone());
                                    visible_ids = automation_visible_definition_ids(&snapshot);
                                    pending_ids.clear();
                                    pending_run_ids.clear();
                                    if !send_event(&tx, &rid, &snapshot) {
                                        return;
                                    }
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(1500)) => {
                        if let Ok(snapshot) = crate::automation::snapshot_event(
                            project_id.as_deref(),
                            include_archived,
                        ) {
                            if last_snapshot.as_ref() != Some(&snapshot) {
                                if automation_snapshot_diff_is_pending_updates(
                                    last_snapshot.as_ref(),
                                    &snapshot,
                                    &pending_ids,
                                    &pending_run_ids,
                                ) {
                                    last_snapshot = Some(snapshot);
                                } else {
                                    visible_ids = automation_visible_definition_ids(&snapshot);
                                    let sent = send_event(&tx, &rid, &snapshot);
                                    last_snapshot = Some(snapshot);
                                    if !sent {
                                        return;
                                    }
                                }
                                pending_ids.clear();
                                pending_run_ids.clear();
                            }
                        }
                    }
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "projectAgent.subscribe" {
        let project_id = payload
            .get("projectId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let mut last: Option<String> = None;
            loop {
                match crate::project_agent::snapshot_event(&project_id) {
                    Ok(event) => {
                        let enc = event.to_string();
                        if last.as_deref() != Some(enc.as_str()) {
                            last = Some(enc);
                            let chunk = serde_json::json!({
                                "_tag": "Chunk", "requestId": rid,
                                "values": [event],
                            });
                            if tx
                                .send(ClientMessage::Text(chunk.to_string().into()))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(_) => {}
                }
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "bots.subscribe" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let mut last: Option<serde_json::Value> = None;
            loop {
                let result = tokio::task::spawn_blocking(crate::bots::checked_snapshot)
                    .await.unwrap_or_else(|_| Err(crate::todo::WsErr("Mates stopped.".into(), None)));
                match result {
                    Ok(snapshot) => {
                        let events = match last.as_ref() {
                            None => vec![serde_json::json!({"type":"snapshot","snapshot":snapshot.clone()})],
                            Some(previous) => crate::bots::diff_events(previous, &snapshot),
                        };
                        if !events.is_empty() {
                            let chunk = serde_json::json!({
                                "_tag": "Chunk", "requestId": rid,
                                "values": events,
                            });
                            if tx.send(ClientMessage::Text(chunk.to_string().into())).is_err() {
                                return;
                            }
                        }
                        last = Some(snapshot);
                    }
                    Err(error) => {
                        let exit = serde_json::json!({
                            "_tag":"Exit", "requestId":rid,
                            "exit":{"_tag":"Failure","cause":[{"_tag":"Fail","error":error_json(error)}]}
                        });
                        let _ = tx.send(ClientMessage::Text(exit.to_string().into()));
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "terminal.subscribeEvents" {
        let mut rx = crate::terminal::subscribe();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            while let Ok(event) = rx.recv().await {
                let chunk =
                    serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [event]});
                if tx
                    .send(ClientMessage::Text(chunk.to_string().into()))
                    .is_err()
                {
                    return;
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "server.subscribeSettings" {
        let (snapshot, mut rx) = crate::server_settings::subscribe();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            // Upstream subscribeServerSettings streams raw {settings} objects
            // (the typed settingsUpdated envelope belongs to subscribeConfig).
            let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [{"settings": snapshot}]});
            if tx
                .send(ClientMessage::Text(chunk.to_string().into()))
                .is_err()
            {
                return;
            }
            while let Ok(settings) = rx.recv().await {
                let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [{"settings": settings}]});
                if tx
                    .send(ClientMessage::Text(chunk.to_string().into()))
                    .is_err()
                {
                    return;
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "canvas.subscribe" {
        let mut rx = crate::design_canvas::canvas_events().subscribe();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            // A fresh subscription repairs changes missed while disconnected.
            let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [{"type": "changed"}]});
            if tx
                .send(ClientMessage::Text(chunk.to_string().into()))
                .is_err()
            {
                return;
            }
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [event]});
                        if tx
                            .send(ClientMessage::Text(chunk.to_string().into()))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Missed invalidations collapse into one repair signal.
                        let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [{"type": "changed"}]});
                        if tx
                            .send(ClientMessage::Text(chunk.to_string().into()))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "server.subscribeLifecycle" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let events = crate::server_lifecycle::snapshot_events();
            let chunk = serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": events});
            let _ = tx.send(ClientMessage::Text(chunk.to_string().into()));
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "server.subscribeConfig" {
        let mut rx = crate::server_settings::changes();
        let mut keybindings_rx = crate::server_keybindings::subscribe_changes();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let send_event = |event: serde_json::Value| -> bool {
                let chunk =
                    serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [event]});
                tx.send(ClientMessage::Text(chunk.to_string().into()))
                    .is_ok()
            };
            let event = serde_json::json!({
                "type": "snapshot",
                "config": crate::server_lifecycle::get_config(),
            });
            if !send_event(event) {
                return;
            }
            loop {
                tokio::select! {
                    settings = rx.recv() => {
                        match settings {
                            Ok(settings) => {
                                let event = serde_json::json!({"type": "settingsUpdated", "payload": {"settings": settings}});
                                if !send_event(event) {
                                    return;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        }
                    }
                    changed = keybindings_rx.recv() => {
                        match changed {
                            Ok(()) => {
                                let state = crate::server_keybindings::config_state();
                                let issues = state.get("issues").cloned().unwrap_or_else(|| serde_json::json!([]));
                                // Upstream emits only invalidation metadata here; clients refetch
                                // server.getConfig rather than trusting a partial keybindings payload.
                                let event = serde_json::json!({
                                    "type": "configUpdated",
                                    "payload": {"issues": issues, "providers": []},
                                });
                                if !send_event(event) {
                                    return;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        }
                    }
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "server.subscribeProviderStatuses" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let hide_identity = session_role != "owner";
        let task = tokio::spawn(async move {
            // Serve the cached provider-status snapshots upstream writes to
            // userdata/provider-status/*.json; re-emit when they change.
            let mut last = String::new();
            loop {
                let mut providers = crate::provider_cache::provider_statuses();
                if hide_identity {
                    for status in &mut providers {
                        if let Some(object) = status.as_object_mut() {
                            object.remove("accountEmail");
                            object.remove("accountOrganization");
                        }
                    }
                }
                let text = serde_json::to_string(&providers).unwrap_or_default();
                if text != last {
                    last = text;
                    let chunk = serde_json::json!({
                        "_tag": "Chunk", "requestId": rid,
                        "values": [{"providers": providers}],
                    });
                    if tx
                        .send(ClientMessage::Text(chunk.to_string().into()))
                        .is_err()
                    {
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "server.subscribeKeepAwake" {
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let mut last_state: Option<String> = None;
            let send_state = |state_hint: &mut Option<String>| -> Option<String> {
                let state = crate::server_lifecycle::keep_awake_state();
                let comparable = state.to_string();
                if comparable == *state_hint.as_ref().unwrap_or(&String::new()) {
                    return None;
                }
                *state_hint = Some(comparable);
                Some(serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [{"keepAwake": state}]}).to_string())
            };
            if let Some(chunk) = send_state(&mut last_state) {
                if tx.send(ClientMessage::Text(chunk.into())).is_err() {
                    return;
                }
            }
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if let Some(chunk) = send_state(&mut last_state) {
                    if tx.send(ClientMessage::Text(chunk.into())).is_err() {
                        return;
                    }
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    if tag == "todo.subscribe" {
        // Snapshot first, then every change — mirrors `streamChanges`
        // (subscribe-then-read ordering is preserved by the store lock).
        let todos = todos.clone();
        let tx = native_tx.clone();
        let rid = request_id.clone();
        let task = tokio::spawn(async move {
            let mut rx = todos.subscribe();
            if let Ok(serde_json::Value::Object(mut snapshot)) =
                todos.handle("todo.list", serde_json::Value::Null)
            {
                let event = serde_json::json!({"type": "snapshot", "todos": snapshot.remove("todos").unwrap_or(serde_json::json!([]))});
                let chunk =
                    serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [event]});
                if tx
                    .send(ClientMessage::Text(chunk.to_string().into()))
                    .is_err()
                {
                    return;
                }
            }
            while let Ok(event) = rx.recv().await {
                let chunk =
                    serde_json::json!({"_tag": "Chunk", "requestId": rid, "values": [event]});
                if tx
                    .send(ClientMessage::Text(chunk.to_string().into()))
                    .is_err()
                {
                    return;
                }
            }
        });
        if let Ok(mut map) = streams.lock() {
            map.insert(rpc_id_key(&request_id), task);
        }
        return Some(None);
    }
    let outcome = if tag == "secretRequest.answer" {
        crate::secret_requests::answer_secret_request(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "filesystem.browse" {
        crate::fs_browse::browse(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.listWorktrees" {
        crate::list_worktrees::list_worktrees()
            .map(Some)
            .map_err(error_json)
    } else if tag.starts_with("terminal.") {
        let terminal_id = payload
            .get("terminalId")
            .and_then(Value::as_str)
            .unwrap_or("default");
        if tag == "terminal.open" || tag == "terminal.restart" {
            crate::terminal::reset_terminal_title_buffer(
                payload.get("threadId").and_then(Value::as_str).unwrap_or(""),
                Some(terminal_id),
            );
        } else if tag == "terminal.close" {
            crate::terminal::reset_terminal_title_buffer(
                payload.get("threadId").and_then(Value::as_str).unwrap_or(""),
                payload.get("terminalId").and_then(Value::as_str),
            );
        }
        let result = crate::terminal::handle(tag, &payload).map_err(error_json);
        if result.is_ok() && tag == "terminal.write" {
            if let (Some(thread_id), Some(data)) = (
                payload.get("threadId").and_then(Value::as_str),
                payload.get("data").and_then(Value::as_str),
            ) {
                crate::terminal::maybe_auto_rename_terminal_thread(thread_id, terminal_id, data);
            }
        }
        result
    } else if tag == "server.upsertKeybinding" {
        crate::server_keybindings::upsert_keybinding(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.editKeybindings" {
        crate::server_keybindings::edit_keybindings(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.getDiagnostics" {
        crate::server_diagnostics::get_diagnostics()
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.listLocalServers" {
        crate::server_local_servers::list_local_servers()
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.stopLocalServer" {
        crate::server_local_servers::stop_local_server(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.desktopUpdateStatus" {
        crate::server_desktop_update::desktop_update_status(desktop_update_authority)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.desktopUpdate" {
        crate::server_desktop_update::desktop_update(&payload, desktop_update_authority)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.getConfig" {
        Ok(Some(crate::server_lifecycle::get_config()))
    } else if crate::mods::handles(tag) {
        crate::mods::handle(tag, &payload)
            .map(Some)
            .map_err(|msg| error_json(crate::todo::WsErr(msg, Some("ModError"))))
    } else if tag.starts_with("stats.") {
        crate::stats::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.getSettings" {
        crate::server_settings::get_settings(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.updateSettings" {
        crate::server_settings::update_settings(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.getAutoGateStatus" {
        Ok(Some(crate::auto_gate::status()))
    } else if tag.starts_with("projects.readFile")
        || tag == "projects.writeFile"
        || tag == "projects.formatText"
        || tag == "projects.formatFile"
        || tag == "projects.searchContent"
        || tag == "projects.createLocalFilePreviewGrant"
    {
        crate::projects_fileops::handle(tag, &payload).map_err(error_json)
    } else if tag == "projects.listDevServers" {
        crate::projects_devserver::list_dev_servers()
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.runDevServer" {
        crate::projects_devserver::run_dev_server(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.stopDevServer" {
        crate::projects_devserver::stop_dev_server(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.resolveWorkspaceFileReferences" {
        crate::projects_refs::resolve_workspace_file_references(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.resolveOutOfRootFileReference" {
        crate::projects_refs::resolve_out_of_root_file_reference(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.prewarmSearchIndex" {
        crate::projects_search::prewarm_search_index(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.searchEntries" {
        crate::projects_search::search_entries(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.searchLocalEntries" {
        crate::projects_search::search_local_entries(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.discoverScripts" {
        crate::projects_fs::discover_scripts(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "projects.listDirectories" {
        crate::projects_fs::list_directories(&payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::git_domain::handles(tag)
        || crate::git_pr::handles(tag)
        || crate::git_handoff::handles(tag)
    {
        let result = if crate::git_pr::handles(tag) {
            crate::git_pr::handle(tag, &payload)
        } else if crate::git_handoff::handles(tag) {
            crate::git_handoff::handle(&payload).map(Some)
        } else {
            crate::git_domain::handle(tag, &payload)
        };
        match result {
            Ok(value) => Ok(value),
            Err(e) => Err(error_json(e)),
        }
    } else if tag == "server.getEnvironment" {
        crate::server_env::get_environment(&crate::todo::state_dir())
            .map_err(crate::todo::err_pub)
            .map(Some)
            .map_err(error_json)
    } else if tag == "server.getRuntimeStatus" {
        Ok(Some(crate::runtime_status::get_runtime_status()))
    } else if tag == "shell.openInEditor" {
        crate::shell_editor::open_in_editor(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "orchestration.getSnapshot" {
        crate::orchestration_snapshot::get_snapshot()
            .map(Some)
            .map_err(error_json)
    } else if tag == "orchestration.getShellSnapshot" {
        crate::orchestration_snapshot::get_shell_snapshot()
            .map(Some)
            .map_err(error_json)
    } else if tag == "orchestration.getThreadDetailSnapshot" {
        crate::orchestration_snapshot::get_thread_detail_snapshot(&payload)
            .map(Some)
            .map_err(error_json)
    } else if tag == "orchestration.searchThreads" {
        crate::orchestration_snapshot::search_threads(&payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::orchestration_engine::handles(tag) {
        crate::orchestration_engine::handle_with_principal(
            tag,
            &payload,
            attachment_principal.clone(),
        )
        .map(Some)
        .map_err(error_json)
    } else if tag.starts_with("mind.") {
        crate::mind::handle_rpc(tag, &payload).map_err(error_json)
    } else if crate::design_canvas_rpc::handles(tag) {
        crate::design_canvas_rpc::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::orchestration_reads::handles(tag) {
        crate::orchestration_reads::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::skills_catalog::handles(tag) {
        crate::skills_catalog::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::project_imports::handles(tag) {
        crate::project_imports::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::computer_audit::handles(tag) {
        crate::computer_audit::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::device_sim::handles(tag) {
        crate::device_sim::handle(tag, &payload)
            .map(Some)
            .map_err(|m| error_json(crate::todo::WsErr(m, None)))
    } else if tag.starts_with("computer.") {
        match crate::computer_native::handle(tag, &payload) {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(message)) => Err(error_json(crate::todo::WsErr(message, None))),
            None => Ok(None),
        }
    } else if crate::provider_cache::handles(tag) {
        crate::provider_cache::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::projects_provision::handles(tag) {
        crate::projects_provision::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::editor_debug::handles(tag) {
        crate::editor_debug::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::editor_intelligence::handles(tag) {
        crate::editor_intelligence::handle(tag, &payload).map_err(error_json)
    } else if tag == "agentGateway.call" {
        crate::agent_gateway_mcp::handle_ws_call(&payload)
            .await
            .map(Some)
            .map_err(error_json)
    } else if crate::voice_transcription::handles(tag) {
        crate::voice_transcription::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::textgen::handles(tag) {
        crate::textgen::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::account::handles(tag) {
        crate::account::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::hosts::handles(tag) {
        crate::hosts::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::device::handles(tag) {
        crate::device::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::editor::handles(tag) {
        crate::editor::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::studio::handles(tag) {
        crate::studio::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::project_agent::handles(tag) {
        crate::project_agent::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::automation::handles(tag) {
        crate::automation::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if crate::pull_requests::handles(tag) {
        crate::pull_requests::handle(tag, &payload)
            .map(Some)
            .map_err(error_json)
    } else if tag.starts_with("githubInbox.") {
        crate::github_inbox::handle(tag, &payload)
            .map_err(error_json)
            .and_then(|v| match v {
                Some(v) => Ok(Some(v)),
                None => Err(error_json(crate::todo::WsErr(
                    format!("unhandled native tag {tag}"),
                    Some("DISPATCH"),
                ))),
            })
    } else {
        todos.handle(tag, payload).map(Some).map_err(error_json)
    };
    let outcome = outcome.map(|value| {
        value.map(|mut value| {
            if session_role != "owner"
                && (tag == "server.refreshProviders" || tag == "server.updateProvider")
            {
                strip_provider_account_identity(&mut value);
            }
            value
        })
    });
    let exit = match outcome {
        // `Schema.Void` successes encode without a `value` key.
        Ok(value) => match value {
            Some(value) => serde_json::json!({"_tag": "Success", "value": value}),
            None => serde_json::json!({"_tag": "Success"}),
        },
        Err(error) => serde_json::json!({
            "_tag": "Failure",
            "cause": [{
                "_tag": "Fail",
                "error": error,
            }]
        }),
    };
    let reply = serde_json::json!({"_tag": "Exit", "requestId": request_id, "exit": exit});
    Some(Some(ClientMessage::Text(reply.to_string().into())))
}

fn error_json(crate::todo::WsErr(message, code): crate::todo::WsErr) -> serde_json::Value {
    if let Some(encoded_reason) = code.and_then(|c| c.strip_prefix("PR_UNAVAILABLE:")) {
        let mut parts = encoded_reason.split('\u{1f}');
        let reason = parts.next().unwrap_or(encoded_reason);
        let retry_at = parts.next();
        let mut error = serde_json::json!({
            "_tag": "PullRequestsUnavailableError",
            "reason": reason,
            "message": message,
        });
        if let Some(retry_at) = retry_at {
            error["retryAt"] = serde_json::Value::String(retry_at.to_string());
        }
        return error;
    }
    let retryable = matches!(code, Some("NETWORK_ERROR"))
        || (matches!(code, Some("CLONE_FAILED"))
            && message != "The cloned repository's origin does not match the requested GitHub repository.");
    serde_json::json!({
        "_tag": "WsRpcError",
        "message": message,
        "code": code,
        "retryable": retryable,
    })
}

async fn serve_native_socket(
    client: WebSocket,
    todos: std::sync::Arc<crate::todo::TodoStore>,
    desktop_update_authority: Option<String>,
    session_role: String,
    attachment_principal: crate::attachments_http::ManagedAttachmentPrincipal,
) {
    // No usable original is running: serve every frame natively. Handled tags get
    // their normal reply; anything else answers an Exit failure so callers
    // never hang waiting for an upstream that does not exist.
    eprintln!("ws_relay: serving socket natively (upstream unavailable or disabled)");
    let (mut client_tx, mut client_rx) = client.split();
    let (native_tx, mut native_rx) = unbounded_channel::<ClientMessage>();
    let streams: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, tokio::task::JoinHandle<()>>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let streams_in = streams.clone();
    let stream_namespace = format!("ws-{}", crate::os_random::uuid_v4());
    let writer = tokio::spawn(async move {
        while let Some(m) = native_rx.recv().await {
            if client_tx.send(m).await.is_err() {
                break;
            }
        }
    });
    while let Some(msg) = client_rx.next().await {
        match msg {
            Ok(ClientMessage::Text(t)) => {
                if std::env::var("SYNARA_TAP_NATIVE").is_ok() {
                    let snippet: String = t.chars().take(220).collect();
                    eprintln!("ws_native_in: {snippet}");
                }
                // Effect-rpc application-level liveness: the client's pinger
                // replaces the connection after one missed pong, so these
                // must be answered before anything else.
                if t.contains("\"_tag\":\"Ping\"") || t.contains("\"_tag\": \"Ping\"") {
                    let _ = native_tx.send(ClientMessage::Text(
                        "{\"_tag\":\"Pong\"}".to_string().into(),
                    ));
                    continue;
                }
                // Effect-rpc stream cancellation: the client interrupts
                // streams on unmount/reconnect (React StrictMode double
                // mounts every subscription at boot). Without this the
                // aborted pollers leak and keep hammering the snapshot
                // cache for the rest of the connection.
                if t.contains("\"_tag\":\"Interrupt\"") {
                    if let Ok(m) = serde_json::from_str::<serde_json::Value>(&t) {
                        let rid = m
                            .get("requestId")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        let key = rpc_id_key(&rid);
                        crate::projects_provision::cancel_stream(&format!(
                            "{stream_namespace}:{key}"
                        ));
                        if let Ok(mut map) = streams_in.lock() {
                            if let Some(task) = map.remove(&key) {
                                task.abort();
                            }
                        }
                    }
                    continue;
                }
                if let Some(reply) = intercept_todo(
                    &t,
                    &todos,
                    &native_tx,
                    &streams_in,
                    &stream_namespace,
                    desktop_update_authority.as_deref(),
                    session_role.as_str(),
                    &attachment_principal,
                )
                .await
                {
                    if let Some(reply) = reply {
                        let _ = native_tx.send(reply);
                    }
                    continue;
                }
                if let Ok(m2) = serde_json::from_str::<serde_json::Value>(&t)
                    && m2.get("_tag").and_then(|v| v.as_str()) == Some("Request")
                {
                    let rid = m2
                        .get("id")
                        .cloned()
                        .unwrap_or(serde_json::Value::String(String::new()));
                    let tag_s = m2.get("tag").and_then(|v| v.as_str()).unwrap_or("");
                    let reply = serde_json::json!({
                        "_tag": "Exit", "requestId": rid,
                        "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
                            "_tag": "WsRpcError",
                            "message": format!("{tag_s} requires the original server, which is unavailable"),
                            "code": null, "retryable": false}}]}
                    });
                    let _ = native_tx.send(ClientMessage::Text(reply.to_string().into()));
                }
            }
            Ok(ClientMessage::Ping(p)) => {
                let _ = native_tx.send(ClientMessage::Pong(p));
            }
            Ok(ClientMessage::Close(frame)) => {
                if std::env::var("SYNARA_TAP_NATIVE").is_ok() {
                    eprintln!("ws_native: client closed connection: {frame:?}");
                }
                break;
            }
            Err(e) => {
                if std::env::var("SYNARA_TAP_NATIVE").is_ok() {
                    eprintln!("ws_native: socket read error, dropping connection: {e}");
                }
                break;
            }
            _ => {}
        }
    }
    if std::env::var("SYNARA_TAP_NATIVE").is_ok() {
        eprintln!("ws_native: connection read loop ended");
    }
    // The connection is gone: every stream task spawned for it must die
    // here. Their pollers hold clones of native_tx and only notice the
    // disconnect when a send fails — but idle subscriptions send nothing
    // for minutes at a time, so without an explicit abort each reconnect
    // would strand a generation of sqlite-polling zombie tasks (and the
    // writer itself, which waits for all senders to drop).
    if let Ok(mut map) = streams.lock() {
        for (key, task) in map.drain() {
            crate::projects_provision::cancel_stream(&format!("{stream_namespace}:{key}"));
            task.abort();
        }
    }
    drop(native_tx);
    let _ = writer.await;
}

async fn relay(
    client: WebSocket,
    original: AppState,
    _uri: Uri,
    _headers: HeaderMap,
    _intercept: bool,
    authenticated_session: Option<crate::auth_http::AuthenticatedSession>,
) {
    let todos = original.todos.clone();
    let session_role = authenticated_session
        .as_ref()
        .map(|session| session.role.clone())
        .unwrap_or_else(|| "owner".to_string());
    let attachment_principal = authenticated_session
        .as_ref()
        .map(|session| {
            crate::remote_attachment_session::attachment_principal_for_session(&session.session_id)
        })
        .unwrap_or_else(crate::attachments_http::ManagedAttachmentPrincipal::local_loopback);
    let desktop_update_authority = authenticated_session.and_then(|session| {
        (session.role == "owner").then(|| format!("owner:{}", session.session_id))
    });
    serve_native_socket(
        client,
        todos,
        desktop_update_authority,
        session_role.clone(),
        attachment_principal,
    )
    .await;
}

#[cfg(test)]
mod admission_tests {
    use axum::http::{HeaderMap, Uri};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut out = HeaderMap::new();
        for (name, value) in pairs {
            out.insert(
                axum::http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        out
    }

    const WS_AUTH_ENV_KEYS: &[&str] = &[
        "SYNARA_AUTH_TOKEN",
        "SYNARA_HOST",
        "SYNARA_PUBLIC_URL",
        "SYNARA_SSH_FORWARD_PORT",
        "SYNARA_MODE",
    ];

    struct EnvGuard {
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvGuard {
        fn set(values: &[(&'static str, Option<&str>)]) -> Self {
            let previous = WS_AUTH_ENV_KEYS
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect();
            unsafe {
                for key in WS_AUTH_ENV_KEYS {
                    std::env::remove_var(key);
                }
                for (key, value) in values {
                    if let Some(value) = value {
                        std::env::set_var(key, value);
                    }
                }
            }
            Self { previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                for (key, value) in self.previous.drain(..) {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    #[test]
    fn loopback_feature_socket_without_credentials_is_local() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _remote = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let _env = EnvGuard::set(&[]);
        let headers = headers(&[]);
        let uri: Uri = "/ws".parse().unwrap();
        assert!(
            super::authenticate_rpc_websocket_upgrade(&headers, &uri)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn explicit_invalid_websocket_ticket_is_rejected() {
        let headers = headers(&[]);
        let uri: Uri = "/ws?wsToken=not-a-valid-ticket".parse().unwrap();
        let Err(response) = super::authenticate_rpc_websocket_upgrade(&headers, &uri) else {
            panic!("invalid websocket ticket must be rejected");
        };
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], "Unauthorized request.");
    }

    #[test]
    fn authenticated_socket_paths_match_upstream() {
        assert!(super::authenticated_websocket_path("/ws"));
        assert!(super::authenticated_websocket_path("/ws/device-frames"));
        assert!(super::authenticated_websocket_path("/ws/computer-frames"));
        assert!(super::authenticated_websocket_path("/ws/bootstrap"));
    }

    #[test]
    fn provider_identity_filter_removes_only_account_labels() {
        let mut value = serde_json::json!({"providers": [{
            "provider": "codex",
            "accountEmail": "owner@example.com",
            "accountOrganization": "private-org",
            "available": true
        }]});
        super::strip_provider_account_identity(&mut value);
        let status = &value["providers"][0];
        assert!(status.get("accountEmail").is_none());
        assert!(status.get("accountOrganization").is_none());
        assert_eq!(status.get("available"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn owner_only_rpc_tags_match_upstream_boundary() {
        assert!(super::owner_only_rpc(
            "account.status",
            &serde_json::json!({})
        ));
        assert!(super::owner_only_rpc("hosts.list", &serde_json::json!({})));
        assert!(super::owner_only_rpc(
            "hosts.listSessions",
            &serde_json::json!({})
        ));
        assert!(super::owner_only_rpc(
            "hosts.endSession",
            &serde_json::json!({"sessionId": "session-1"})
        ));
        assert!(super::owner_only_rpc(
            "stats.getUsageAnalytics",
            &serde_json::json!({"scope": "mac"})
        ));
        assert!(!super::owner_only_rpc(
            "stats.getUsageAnalytics",
            &serde_json::json!({"scope": "synara"})
        ));
        assert!(super::owner_only_rpc(
            "server.updateSettings",
            &serde_json::json!({"legacyProviders": {}})
        ));
        assert!(!super::owner_only_rpc(
            "server.updateSettings",
            &serde_json::json!({})
        ));
        assert!(super::owner_only_rpc(
            "mind.update",
            &serde_json::json!({"projectId":"project","memoryId":"memory","text":"fact"})
        ));
        assert!(super::owner_only_rpc(
            "mind.list",
            &serde_json::json!({"projectId":"project"})
        ));
        assert!(!super::owner_only_rpc(
            "orchestration.getSnapshot",
            &serde_json::json!({})
        ));
    }

    #[tokio::test]
    async fn canvas_list_rpc_is_admitted() {
        let _g = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        unsafe {
            std::env::set_var("SYNARA_DESIGN_CANVAS", "1");
        }
        let dir = std::env::temp_dir().join(format!(
            "synara-ws-canvas-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        unsafe {
            std::env::set_var("SYNARA_HOME", dir.to_str().unwrap());
        }
        let todos = crate::todo::TodoStore::open(dir.to_str().unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let streams = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let request = r#"{"_tag":"Request","id":"cv-list","tag":"canvas.list","payload":{}}"#;
        let principal = crate::attachments_http::ManagedAttachmentPrincipal::local_loopback();
        let reply = super::intercept_todo(
            request, &todos, &tx, &streams, "test", None, "owner", &principal,
        )
        .await
        .flatten()
        .expect("canvas.list should be handled natively");
        let text = match reply {
            super::ClientMessage::Text(text) => text.to_string(),
            _ => panic!("expected text reply"),
        };
        assert!(
            text.contains("cv-list"),
            "reply should echo request id: {text}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn auto_gate_status_rpc_is_admitted() {
        let dir = std::env::temp_dir().join(format!(
            "synara-ws-autogate-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let todos = crate::todo::TodoStore::open(dir.to_str().unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let streams = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let request =
            r#"{"_tag":"Request","id":"ag-status","tag":"server.getAutoGateStatus","payload":{}}"#;
        let principal = crate::attachments_http::ManagedAttachmentPrincipal::local_loopback();
        let reply = super::intercept_todo(
            request, &todos, &tx, &streams, "test", None, "owner", &principal,
        )
        .await
        .flatten()
        .expect("auto gate status should be handled natively");
        let text = match reply {
            super::ClientMessage::Text(text) => text.to_string(),
            _ => panic!("expected text reply"),
        };
        assert!(text.contains("auto-0.4b"));
        assert!(text.contains("modelDir"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn auto_gate_download_rpc_is_admitted_without_blocking_socket() {
        let dir = std::env::temp_dir().join(format!(
            "synara-ws-autogate-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let todos = crate::todo::TodoStore::open(dir.to_str().unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let streams = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let request = r#"{"_tag":"Request","id":"ag-download","tag":"server.downloadAutoGateModel","payload":{}}"#;
        let principal = crate::attachments_http::ManagedAttachmentPrincipal::local_loopback();
        let reply = super::intercept_todo(
            request, &todos, &tx, &streams, "test", None, "owner", &principal,
        )
        .await;
        assert!(matches!(reply, Some(None)));
        if let Ok(mut map) = streams.lock() {
            for (_, task) in map.drain() {
                task.abort();
            }
        } else {
            panic!("download task should be registered");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn client_role_cannot_read_owner_account_state() {
        let dir = std::env::temp_dir().join(format!(
            "synara-ws-auth-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let todos = crate::todo::TodoStore::open(dir.to_str().unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let streams = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let request = r#"{"_tag":"Request","id":"1","tag":"account.status","payload":{}}"#;
        let principal = crate::attachments_http::ManagedAttachmentPrincipal::local_loopback();
        let reply = super::intercept_todo(
            request, &todos, &tx, &streams, "test", None, "client", &principal,
        )
        .await
        .flatten()
        .expect("owner-only RPC should produce a refusal");
        let text = match reply {
            super::ClientMessage::Text(text) => text.to_string(),
            _ => panic!("expected text refusal"),
        };
        assert!(text.contains("Owner authorization is required"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn only_owner_can_end_remote_session() {
        let _guard = crate::remote_sessions::test_lock();
        let dir = std::env::temp_dir().join(format!(
            "synara-ws-end-session-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let todos = crate::todo::TodoStore::open(dir.to_str().unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let streams = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let (session_id, mut close_rx) =
            crate::remote_sessions::add("jkt-owner", "user-1", "direct", u64::MAX);
        let request = serde_json::json!({
            "_tag": "Request",
            "id": "end-client",
            "tag": "hosts.endSession",
            "payload": {"sessionId": session_id},
        })
        .to_string();
        let principal = crate::attachments_http::ManagedAttachmentPrincipal::local_loopback();
        let refused = super::intercept_todo(
            &request, &todos, &tx, &streams, "test", None, "client", &principal,
        )
        .await
        .flatten()
        .expect("owner-only RPC should produce a refusal");
        let refused_text = match refused {
            super::ClientMessage::Text(text) => text.to_string(),
            _ => panic!("expected text refusal"),
        };
        assert!(refused_text.contains("Owner authorization is required"));
        assert!(close_rx.try_recv().is_err());
        assert!(crate::remote_sessions::list()
            .iter()
            .any(|session| session["id"] == session_id));

        let accepted = super::intercept_todo(
            &request, &todos, &tx, &streams, "test", None, "owner", &principal,
        )
        .await
        .flatten()
        .expect("owner endSession should be handled natively");
        let accepted_text = match accepted {
            super::ClientMessage::Text(text) => text.to_string(),
            _ => panic!("expected text reply"),
        };
        assert!(accepted_text.contains("end-client"));
        assert_eq!(
            close_rx.try_recv().ok(),
            Some(crate::remote_sessions::SessionClose::new(
                crate::remote_sessions::HOST_SESSION_CLOSE_REVOKED,
                "ended by host owner"
            ))
        );
        assert!(!crate::remote_sessions::list()
            .iter()
            .any(|session| session["id"] == session_id));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unrelated_browser_origin_is_rejected_but_absent_origin_is_allowed() {
        let browser = headers(&[
            ("host", "127.0.0.1:8080"),
            ("origin", "http://evil.example"),
        ]);
        assert!(super::reject_untrusted_websocket_origin(&browser));
        let cli = headers(&[("host", "127.0.0.1:8080")]);
        assert!(!super::reject_untrusted_websocket_origin(&cli));
    }

    #[test]
    fn session_cookie_detection_matches_upstream_shape() {
        assert!(super::has_session_cookie("synara_session=abc"));
        assert!(super::has_session_cookie(
            "other=1; synara_session_8580=abc"
        ));
        assert!(super::has_session_cookie("synara_session_0=abc"));
        assert!(super::has_session_cookie("synara_session = abc"));
        assert!(super::has_session_cookie("synara_session= abc "));
        assert!(!super::has_session_cookie("x-synara_session=abc"));
        assert!(!super::has_session_cookie("synara_session_x=abc"));
        assert!(!super::has_session_cookie("synara_session_=abc"));
        assert!(!super::has_session_cookie("synara_session_123abc=abc"));
        assert!(!super::has_session_cookie("synara_session="));
        assert!(!super::has_session_cookie("synara_session=   "));
        assert!(!super::has_session_cookie("synara_session"));
    }

    #[test]
    fn rpc_upgrade_route_precedence_matches_upstream() {
        use super::rpc_upgrade_route_is_local as route;
        // A trusted local legacy token wins over a stale browser cookie once
        // remote billing is enforced.
        assert!(route(true, true, true, false));
        // Enforcement removes implicit loopback trust.
        assert!(!route(true, false, false, true));
        // Explicit credentials are never promoted to local trust.
        assert!(!route(false, true, false, true));
        // While unenforced, an explicit credential outranks the legacy token.
        assert!(!route(false, true, true, true));
        // Without an explicit credential, implicit loopback and the trusted
        // loopback legacy token stay local.
        assert!(route(false, false, false, true));
        assert!(route(false, false, true, false));
        assert!(!route(false, false, false, false));
    }

    #[test]
    fn explicit_session_cookie_variants_suppress_loopback_local_trust() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _remote = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let _env = EnvGuard::set(&[]);
        let uri: Uri = "/ws".parse().unwrap();
        let active_cookie = crate::auth_http::session_cookie_name();
        for cookie_header in [
            format!("{active_cookie}=stale"),
            "other=1; synara_session_8580=stale".to_string(),
            "synara_session_0=stale".to_string(),
            "synara_session_12345=stale".to_string(),
            "synara_session = stale".to_string(),
        ] {
            let request_headers = headers(&[("cookie", &cookie_header)]);
            let Err(response) =
                super::authenticate_rpc_websocket_upgrade(&request_headers, &uri)
            else {
                panic!("explicit cookie {cookie_header:?} must not be implicit-local");
            };
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }
        let mut multi_cookie = HeaderMap::new();
        multi_cookie.append(
            axum::http::header::COOKIE,
            "other=1".parse().unwrap(),
        );
        multi_cookie.append(
            axum::http::header::COOKIE,
            "synara_session_8580=stale".parse().unwrap(),
        );
        assert!(super::authenticate_rpc_websocket_upgrade(&multi_cookie, &uri).is_err());

        for cookie_header in [
            "other=1",
            "synara_session=",
            "synara_session=   ",
            "synara_session_x=stale",
            "synara_session_=stale",
            "synara_session_123abc=stale",
            "x-synara_session=stale",
            "synara_session",
        ] {
            let request_headers = headers(&[("cookie", cookie_header)]);
            assert!(
                matches!(
                    super::authenticate_rpc_websocket_upgrade(&request_headers, &uri),
                    Ok(None)
                ),
                "{cookie_header:?} must stay implicit-local"
            );
        }

        // Presence of the wsToken parameter is explicit even when blank.
        let blank_ws_token: Uri = "/ws?wsToken=".parse().unwrap();
        let Err(response) = super::authenticate_rpc_websocket_upgrade(&HeaderMap::new(), &blank_ws_token)
        else {
            panic!("blank wsToken parameter must suppress implicit-local trust");
        };
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);

        let no_locals: Uri = "/ws".parse().unwrap();
        assert!(matches!(
            super::authenticate_rpc_websocket_upgrade(
                &headers(&[("authorization", "")]),
                &no_locals
            ),
            Ok(None)
        ));
        let Err(response) = super::authenticate_rpc_websocket_upgrade(
            &headers(&[("authorization", "Bearer bogus")]),
            &no_locals,
        ) else {
            panic!("explicit bearer must suppress implicit-local trust");
        };
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn trusted_local_legacy_token_precedes_stale_cookie_under_billing_enforcement() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _remote = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let _env = EnvGuard::set(&[
            ("SYNARA_AUTH_TOKEN", Some("desktop-secret")),
            ("SYNARA_HOST", Some("127.0.0.1")),
        ]);
        let stale_cookie = headers(&[("cookie", "synara_session=stale-browser-session")]);
        let legacy_uri: Uri = "/ws?token=desktop-secret".parse().unwrap();

        crate::remote_sessions::set_remote_billing_enforced(true);
        assert!(
            matches!(
                super::authenticate_rpc_websocket_upgrade(&stale_cookie, &legacy_uri),
                Ok(None)
            ),
            "trusted legacy token must retain local authority with a stale cookie"
        );
        assert!(
            matches!(
                super::remote_owner_authorized(&stale_cookie, &legacy_uri),
                Ok(())
            )
        );

        // Explicit credentials outrank the legacy token while unenforced.
        crate::remote_sessions::set_remote_billing_enforced(false);
        let Err(response) =
            super::authenticate_rpc_websocket_upgrade(&stale_cookie, &legacy_uri)
        else {
            panic!("explicit stale cookie must authenticate while unenforced");
        };
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);

        // Without an explicit credential the loopback legacy token remains local.
        assert!(matches!(
            super::authenticate_rpc_websocket_upgrade(&HeaderMap::new(), &legacy_uri),
            Ok(None)
        ));
    }

    #[test]
    fn trusted_local_legacy_token_requires_exact_loopback_private_config() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _remote = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);
        let stale_cookie = headers(&[("cookie", "synara_session=stale-browser-session")]);
        let cases: &[(&[(&str, Option<&str>)], &str)] = &[
            (
                &[("SYNARA_HOST", Some("127.0.0.1"))],
                "/ws?token=desktop-secret",
            ),
            (
                &[
                    ("SYNARA_AUTH_TOKEN", Some("")),
                    ("SYNARA_HOST", Some("127.0.0.1")),
                ],
                "/ws?token=",
            ),
            (
                &[
                    ("SYNARA_AUTH_TOKEN", Some("desktop-secret")),
                    ("SYNARA_HOST", Some("127.0.0.1")),
                ],
                "/ws?token=different",
            ),
            (
                &[
                    ("SYNARA_AUTH_TOKEN", Some("desktop-secret")),
                    ("SYNARA_HOST", Some("0.0.0.0")),
                ],
                "/ws?token=desktop-secret",
            ),
            (
                &[
                    ("SYNARA_AUTH_TOKEN", Some("desktop-secret")),
                    ("SYNARA_HOST", Some("192.168.1.50")),
                ],
                "/ws?token=desktop-secret",
            ),
            (
                &[
                    ("SYNARA_AUTH_TOKEN", Some("desktop-secret")),
                    ("SYNARA_HOST", Some("127.0.0.1")),
                    (
                        "SYNARA_PUBLIC_URL",
                        Some("https://public.example.test"),
                    ),
                ],
                "/ws?token=desktop-secret",
            ),
        ];
        for (env_vars, uri) in cases {
            let _env = EnvGuard::set(env_vars);
            let uri: Uri = uri.parse().unwrap();
            let Err(response) =
                super::authenticate_rpc_websocket_upgrade(&stale_cookie, &uri)
            else {
                panic!("inexact legacy-token config must not stay local: {env_vars:?}");
            };
            assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        }
    }

    fn auth_session(
        session_id: &str,
        access_origin: Option<&str>,
    ) -> crate::auth_http::AuthenticatedSession {
        crate::auth_http::AuthenticatedSession {
            session_id: session_id.to_string(),
            role: "owner".to_string(),
            method: "browser-session-cookie".to_string(),
            access_origin: access_origin.map(str::to_string),
            credential_source: crate::auth_http::CredentialSource::Cookie,
            expires_at: None,
        }
    }

    #[test]
    fn local_socket_session_skips_remote_admission_and_registration() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);
        let session = auth_session("local-session", Some("local"));
        let admission = super::admit_authenticated_socket(Some(&session), true)
            .expect("local session is admitted without a paid guard");
        assert!(admission.registration.is_none());
        assert!(admission.close_rx.is_none());
        assert!(!crate::remote_sessions::remote_connections_open());
    }

    #[tokio::test]
    async fn remote_socket_admission_refuses_without_guard_and_registers_when_admitted() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);
        for origin in [Some("remote"), None] {
            let session = auth_session("remote-session", origin);
            let Err(response) = super::admit_authenticated_socket(Some(&session), true) else {
                panic!("remote session without an admission guard must be refused");
            };
            assert_eq!(
                response.status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                parsed["error"],
                crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE
            );
        }
        assert!(!crate::remote_sessions::remote_connections_open());

        let release_guard = crate::remote_sessions::register_admission_guard(
            crate::remote_sessions::AdmissionGuard::new("https://account.example", || true),
        );
        let session = auth_session("remote-session", Some("remote"));
        let admission = super::admit_authenticated_socket(Some(&session), true)
            .expect("admitted remote session");
        let super::SocketRemoteAdmission {
            registration,
            close_rx,
        } = admission;
        let registration = registration.expect("legacy registration");
        let close_rx = close_rx.expect("close signal");
        assert!(crate::remote_sessions::remote_connections_open());
        crate::remote_sessions::close_all_with(
            "Remote authorization unavailable",
            crate::remote_sessions::REMOTE_SESSION_RESTART_CLOSE_CODE,
        );
        assert!(!matches!(close_rx.has_changed(), Ok(false)));
        assert!(!crate::remote_sessions::remote_connections_open());
        drop(registration);
        crate::remote_sessions::close_all_with(
            "Remote authorization unavailable",
            crate::remote_sessions::REMOTE_SESSION_RESTART_CLOSE_CODE,
        );
        assert!(!crate::remote_sessions::remote_connections_open());
        drop(release_guard);
    }

    #[test]
    fn dropping_legacy_socket_registration_releases_without_signaling_close() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let session = auth_session("remote-session", Some("remote"));
        let admission = super::admit_authenticated_socket(Some(&session), true)
            .expect("unenforced remote session admitted");
        let registration = admission.registration.expect("legacy registration");
        let close_rx = admission.close_rx.expect("close signal");
        assert!(crate::remote_sessions::remote_connections_open());
        drop(registration);
        assert!(!crate::remote_sessions::remote_connections_open());
        assert!(!close_rx.has_changed().unwrap_or(false));
    }

    #[test]
    fn remote_device_principal_skips_feature_registration_but_frame_sockets_still_register() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);
        let session = auth_session("device-bound-session", Some("remote"));
        let binding = crate::remote_attachment_session::bind_remote_attachment_session(
            &session.session_id,
            crate::remote_attachment_session::RemoteAttachmentScope {
                environment_id: "env-1".to_string(),
                root_fingerprint: "root-fp".to_string(),
                user_id: "user-1".to_string(),
                device_jkt: "device-jkt".to_string(),
                trust_generation: 1,
            },
        );
        assert!(super::admit_authenticated_socket(Some(&session), true).is_err());
        let release_guard = crate::remote_sessions::register_admission_guard(
            crate::remote_sessions::AdmissionGuard::new("https://account.example", || true),
        );
        let feature = super::admit_authenticated_socket(Some(&session), true)
            .expect("bound remote device admitted");
        assert!(feature.registration.is_none());
        assert!(!crate::remote_sessions::remote_connections_open());

        let frame = super::admit_authenticated_socket(Some(&session), false)
            .expect("authenticated frame admitted");
        assert!(frame.registration.is_some());
        assert!(crate::remote_sessions::remote_connections_open());
        drop(frame);
        drop(release_guard);
        drop(binding);
        assert!(!crate::remote_sessions::remote_connections_open());
    }

    #[tokio::test]
    async fn upgrade_authentication_enforces_remote_admission_for_bearer_and_ticket_sessions() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let dir = std::env::temp_dir().join(format!(
            "synara-ws-admission-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(dir.join("userdata")).unwrap();
        let previous = std::env::var("SYNARA_HOME").ok();
        unsafe {
            std::env::set_var("SYNARA_HOME", &dir);
        }
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        crate::migrations::run_pending(&conn).unwrap();
        let local_id = "local-ws-session";
        conn.execute(
            "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'local-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
            rusqlite::params![local_id],
        )
        .unwrap();
        drop(conn);

        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);

        let lease =
            crate::auth_http::issue_remote_lease("remote-user", 60_000, "Remote test lease")
                .expect("remote lease");
        let remote_uri: Uri = "/ws".parse().unwrap();
        let remote_headers = headers(&[("authorization", &format!("Bearer {}", lease.token))]);
        let Err(response) =
            super::authenticate_rpc_websocket_upgrade(&remote_headers, &remote_uri)
        else {
            panic!("remote bearer without admission must be refused");
        };
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (ticket, _) =
            crate::auth_sessions::issue_websocket_ticket(&lease.session_id, now_ms + 60_000)
                .unwrap();
        let ticket_uri: Uri = format!("/ws?wsToken={ticket}").parse().unwrap();
        let Err(response) =
            super::authenticate_rpc_websocket_upgrade(&headers(&[]), &ticket_uri)
        else {
            panic!("remote ticket without admission must be refused");
        };
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );

        let local_token = crate::auth_sessions::issue_session_token(
            local_id,
            "local-user",
            "owner",
            "browser-session-cookie",
        )
        .unwrap();
        let local_headers = headers(&[("authorization", &format!("Bearer {local_token}"))]);
        let local = super::authenticate_rpc_websocket_upgrade(&local_headers, &remote_uri)
            .expect("local session authenticated")
            .expect("local session present");
        assert_eq!(local.access_origin.as_deref(), Some("local"));

        let release_guard = crate::remote_sessions::register_admission_guard(
            crate::remote_sessions::AdmissionGuard::new("https://account.example", || true),
        );
        let remote = super::authenticate_rpc_websocket_upgrade(&remote_headers, &remote_uri)
            .expect("remote session admitted")
            .expect("remote session present");
        assert_eq!(remote.access_origin.as_deref(), Some("remote"));
        let (ticket, _) =
            crate::auth_sessions::issue_websocket_ticket(&lease.session_id, now_ms + 60_000)
                .unwrap();
        let ticket_uri: Uri = format!("/ws?wsToken={ticket}").parse().unwrap();
        let ticketed = super::authenticate_rpc_websocket_upgrade(&headers(&[]), &ticket_uri)
            .expect("ticket admitted")
            .expect("ticketed session present");
        assert_eq!(ticketed.access_origin.as_deref(), Some("remote"));
        drop(release_guard);
        drop(_state);
        drop(_guard);
        match previous {
            Some(value) => unsafe { std::env::set_var("SYNARA_HOME", value) },
            None => unsafe { std::env::remove_var("SYNARA_HOME") },
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn automation_snapshot(
        definitions: Vec<serde_json::Value>,
        runs: Vec<serde_json::Value>,
    ) -> serde_json::Value {
        serde_json::json!({
            "type": "snapshot",
            "definitions": definitions,
            "runs": runs,
            "memories": [],
        })
    }

    fn test_definition(id: &str, updated_at: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "projectId": "project-1",
            "updatedAt": updated_at,
            "archivedAt": null,
        })
    }

    #[test]
    fn automation_snapshot_diff_recognizes_forwarded_definition_events() {
        let previous = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![serde_json::json!({"id": "run-1"})],
        );
        let updated = automation_snapshot(
            vec![test_definition("a", "t2")],
            vec![serde_json::json!({"id": "run-1"})],
        );
        let pending: std::collections::HashSet<String> =
            ["a".to_string()].into_iter().collect();
        assert!(super::automation_snapshot_diff_is_pending_definitions(
            Some(&previous),
            &updated,
            &pending,
        ));

        let created = automation_snapshot(vec![test_definition("a", "t1")], vec![]);
        let empty = automation_snapshot(vec![], vec![]);
        assert!(super::automation_snapshot_diff_is_pending_definitions(
            Some(&empty),
            &created,
            &pending,
        ));
        assert!(super::automation_snapshot_diff_is_pending_definitions(
            Some(&created),
            &empty,
            &pending,
        ));

        let with_other = automation_snapshot(
            vec![test_definition("a", "t2"), test_definition("b", "t1")],
            vec![serde_json::json!({"id": "run-1"})],
        );
        assert!(!super::automation_snapshot_diff_is_pending_definitions(
            Some(&previous),
            &with_other,
            &pending,
        ));
        let with_run = automation_snapshot(
            vec![test_definition("a", "t2")],
            vec![serde_json::json!({"id": "run-2"})],
        );
        assert!(!super::automation_snapshot_diff_is_pending_definitions(
            Some(&previous),
            &with_run,
            &pending,
        ));
        let no_pending = std::collections::HashSet::new();
        assert!(!super::automation_snapshot_diff_is_pending_definitions(
            Some(&previous),
            &updated,
            &no_pending,
        ));
    }

    #[test]
    fn automation_stream_visibility_and_snapshot_ids_follow_scope() {
        let snapshot = automation_snapshot(
            vec![
                test_definition("a", "t1"),
                serde_json::json!({
                    "id": "b",
                    "projectId": "project-2",
                    "updatedAt": "t1",
                    "archivedAt": null,
                }),
            ],
            vec![],
        );
        let ids = super::automation_visible_definition_ids(&snapshot);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains("a"));
        assert!(ids.contains("b"));
        let a = &snapshot["definitions"][0];
        assert!(super::automation_definition_visible(
            a,
            Some("project-1"),
            false
        ));
        assert!(!super::automation_definition_visible(
            a,
            Some("project-2"),
            false
        ));
        let archived = serde_json::json!({
            "id": "a",
            "projectId": "project-1",
            "archivedAt": "t2",
        });
        assert!(!super::automation_definition_visible(
            &archived,
            Some("project-1"),
            false
        ));
        assert!(super::automation_definition_visible(
            &archived,
            Some("project-1"),
            true
        ));
    }

    #[test]
    fn automation_run_visibility_follows_definition_scope() {
        let visible_ids: std::collections::HashSet<String> =
            ["a".to_string()].into_iter().collect();
        let run = serde_json::json!({
            "id": "run-1",
            "automationId": "a",
            "projectId": "project-1",
        });
        assert!(super::automation_run_visible(
            &run,
            Some("project-1"),
            &visible_ids
        ));
        assert!(super::automation_run_visible(&run, None, &visible_ids));
        assert!(!super::automation_run_visible(
            &run,
            Some("project-2"),
            &visible_ids
        ));
        let out_of_scope = serde_json::json!({
            "id": "run-2",
            "automationId": "b",
            "projectId": "project-1",
        });
        assert!(!super::automation_run_visible(
            &out_of_scope,
            Some("project-1"),
            &visible_ids
        ));
    }

    #[test]
    fn automation_snapshot_diff_suppresses_forwarded_read_and_archive_events() {
        let previous = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![
                serde_json::json!({
                    "id": "run-read",
                    "result": {"unread": true, "archivedAt": null},
                }),
                serde_json::json!({
                    "id": "run-archived",
                    "result": {"unread": false, "archivedAt": null},
                }),
            ],
        );
        let read = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![
                serde_json::json!({
                    "id": "run-read",
                    "result": {"unread": false, "archivedAt": null},
                }),
                serde_json::json!({
                    "id": "run-archived",
                    "result": {"unread": false, "archivedAt": null},
                }),
            ],
        );
        let pending_read: std::collections::HashSet<String> =
            ["run-read".to_string()].into_iter().collect();
        let no_pending_definitions: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        assert!(super::automation_snapshot_diff_is_pending_updates(
            Some(&previous),
            &read,
            &no_pending_definitions,
            &pending_read,
        ));

        let archived = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![
                serde_json::json!({
                    "id": "run-read",
                    "result": {"unread": false, "archivedAt": null},
                }),
                serde_json::json!({
                    "id": "run-archived",
                    "result": {"unread": false, "archivedAt": "t2"},
                }),
            ],
        );
        let pending_archive: std::collections::HashSet<String> =
            ["run-archived".to_string()].into_iter().collect();
        assert!(super::automation_snapshot_diff_is_pending_updates(
            Some(&read),
            &archived,
            &no_pending_definitions,
            &pending_archive,
        ));

        let mut with_memory_change = archived.clone();
        with_memory_change["memories"] = serde_json::json!([{"automationId": "a", "content": "m"}]);
        assert!(!super::automation_snapshot_diff_is_pending_updates(
            Some(&read),
            &with_memory_change,
            &no_pending_definitions,
            &pending_archive,
        ));
    }

    #[test]
    fn automation_snapshot_diff_recognizes_forwarded_run_events() {
        let previous = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![serde_json::json!({"id": "run-1", "status": "pending"})],
        );
        let updated = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![serde_json::json!({"id": "run-1", "status": "cancelled"})],
        );
        let pending_definitions: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let pending_runs: std::collections::HashSet<String> =
            ["run-1".to_string()].into_iter().collect();
        assert!(super::automation_snapshot_diff_is_pending_updates(
            Some(&previous),
            &updated,
            &pending_definitions,
            &pending_runs,
        ));

        let with_other_run = automation_snapshot(
            vec![test_definition("a", "t1")],
            vec![
                serde_json::json!({"id": "run-1", "status": "cancelled"}),
                serde_json::json!({"id": "run-2", "status": "pending"}),
            ],
        );
        assert!(!super::automation_snapshot_diff_is_pending_updates(
            Some(&previous),
            &with_other_run,
            &pending_definitions,
            &pending_runs,
        ));

        let with_definition_change = automation_snapshot(
            vec![test_definition("a", "t2")],
            vec![serde_json::json!({"id": "run-1", "status": "cancelled"})],
        );
        assert!(!super::automation_snapshot_diff_is_pending_updates(
            Some(&previous),
            &with_definition_change,
            &pending_definitions,
            &pending_runs,
        ));

        let no_pending_runs: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        assert!(!super::automation_snapshot_diff_is_pending_updates(
            Some(&previous),
            &updated,
            &pending_definitions,
            &no_pending_runs,
        ));
    }
}
