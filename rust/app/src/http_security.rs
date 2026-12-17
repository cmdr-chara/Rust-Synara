//! Shared HTTP admission helpers for local preview/static API routes.
//!
//! Loopback trust is keyed to the request's Host authority, not only to the
//! bind address: Tailscale Serve and similar local proxies reach the server
//! from loopback while exposing it to other devices. Those requests carry the
//! externally visible hostname and therefore must authenticate like any other
//! remote client.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

fn split_authority(authority: &str) -> Option<(String, Option<u16>)> {
    let authority = authority.trim();
    if authority.is_empty()
        || authority
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ')
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_ascii_lowercase();
        let port = if rest.len() == end + 1 {
            None
        } else {
            rest[end + 1..]
                .strip_prefix(':')
                .and_then(|value| value.parse::<u16>().ok())
        };
        return Some((host, port));
    }
    if authority.matches(':').count() > 1 {
        return Some((authority.to_ascii_lowercase(), None));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()),
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.trim_end_matches('.').to_ascii_lowercase(), port))
}

pub(crate) fn request_host(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::HOST)?.to_str().ok()?;
    split_authority(value).map(|(host, _)| host)
}

pub(crate) fn loopback_host_name(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    if host == "::1" {
        return true;
    }
    host.parse::<std::net::Ipv4Addr>()
        .map(|ip| ip.octets()[0] == 127)
        .unwrap_or(false)
}

pub(crate) fn request_host_is_loopback(headers: &HeaderMap) -> bool {
    let Some(host) = request_host(headers) else {
        return true;
    };
    loopback_host_name(&host)
}

fn json_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::CACHE_CONTROL, "no-store")],
        "Unauthorized",
    )
        .into_response()
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        "Forbidden",
    )
        .into_response()
}

pub(crate) fn mutation_origin_required_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::json!({"error": "Trusted request origin required."})),
    )
        .into_response()
}

/// Admission for sensitive HTTP API routes. Pure loopback deployments retain
/// the upstream local-trust behavior; any non-loopback Host authority, public
/// URL, configured token or SSH forward requires a live authenticated session.
/// Browser origins are checked before credentials so cross-origin pages and
/// DNS-rebinding hostnames fail closed.
pub(crate) fn authorize_http_request(
    headers: &HeaderMap,
) -> Result<Option<crate::auth_http::AuthenticatedSession>, Response> {
    if headers.get(header::HOST).is_some() && request_host(headers).is_none() {
        return Err(forbidden());
    }
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(headers);
    let raw_origin = headers.get("origin").and_then(|value| value.to_str().ok());
    if crate::native_ws::should_reject_untrusted_request_origin(raw_origin, &request_origin, cfg) {
        return Err(forbidden());
    }
    if request_host_is_loopback(headers) && !crate::ws_relay::websocket_auth_required() {
        return Ok(None);
    }
    match crate::auth_http::authenticate_http(headers) {
        Ok(Some(session)) => Ok(Some(session)),
        Ok(None) => Err(json_unauthorized()),
        Err(response) => Err(response),
    }
}

/// Mutation admission mirrors upstream `requireAuthenticatedMutationRequest`:
/// verify credentials and remote admission before evaluating mutation-origin
/// CSRF rules, so an unadmitted remote session still surfaces 503 rather than
/// 403. Local loopback trust keeps the existing absent-Origin behavior.
pub(crate) fn authorize_http_mutation_request(
    headers: &HeaderMap,
) -> Result<Option<crate::auth_http::AuthenticatedSession>, Response> {
    if headers.get(header::HOST).is_some() && request_host(headers).is_none() {
        return Err(forbidden());
    }
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(headers);
    let raw_origin = headers.get("origin").and_then(|value| value.to_str().ok());
    if let Some(origin) = crate::native_ws::normalize_cors_origin(raw_origin) {
        if !crate::native_ws::is_trusted_app_origin(Some(origin.as_str()), &request_origin, cfg) {
            return Err(mutation_origin_required_response());
        }
    }
    if request_host_is_loopback(headers) && !crate::ws_relay::websocket_auth_required() {
        if crate::native_ws::should_reject_untrusted_request_origin(
            raw_origin,
            &request_origin,
            cfg,
        ) {
            return Err(mutation_origin_required_response());
        }
        return Ok(None);
    }
    let session = match crate::auth_http::authenticate_http(headers) {
        Ok(Some(session)) => session,
        Ok(None) => return Err(json_unauthorized()),
        Err(response) => return Err(response),
    };
    if crate::native_ws::should_reject_auth_mutation_origin(
        raw_origin,
        &request_origin,
        cfg,
        session.credential_source,
    ) {
        return Err(mutation_origin_required_response());
    }
    Ok(Some(session))
}

/// Upstream `trustedMutationCorsHeaders`: only a normalized, trusted origin
/// receives credentialed CORS headers. Absent or invalid origins contribute no
/// headers; a normalized but untrusted origin returns `None`.
pub(crate) fn trusted_mutation_cors_headers(headers: &HeaderMap) -> Option<HeaderMap> {
    let cfg = crate::native_ws::config();
    let request_origin = crate::native_ws::request_origin(headers);
    let raw_origin = headers.get(header::ORIGIN).and_then(|value| value.to_str().ok());
    let Some(origin) = crate::native_ws::normalize_cors_origin(raw_origin) else {
        return Some(HeaderMap::new());
    };
    if !crate::native_ws::is_trusted_app_origin(Some(origin.as_str()), &request_origin, cfg) {
        return None;
    }
    let mut result = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&origin) {
        result.insert("access-control-allow-origin", value);
    }
    result.insert(
        "access-control-allow-credentials",
        HeaderValue::from_static("true"),
    );
    result.insert(
        "access-control-allow-methods",
        HeaderValue::from_static("POST, OPTIONS"),
    );
    result.insert(
        "access-control-allow-headers",
        HeaderValue::from_static("Content-Type"),
    );
    result.insert(header::VARY, HeaderValue::from_static("Origin"));
    Some(result)
}

pub(crate) fn apply_mutation_cors_headers(response: &mut Response, cors: Option<&HeaderMap>) {
    if let Some(cors) = cors {
        for (name, value) in cors {
            response.headers_mut().insert(name.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_parsing_accepts_loopback_forms() {
        assert!(loopback_host_name("localhost"));
        assert!(loopback_host_name("foo.localhost"));
        assert!(loopback_host_name("127.0.0.1"));
        assert!(loopback_host_name("127.1.2.3"));
        assert!(loopback_host_name("::1"));
        assert!(!loopback_host_name("example.com"));
        assert!(!loopback_host_name("10.0.0.8"));
    }

    #[test]
    fn authority_parser_strips_ports_and_ipv6_brackets() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        assert!(request_host_is_loopback(&headers));
        headers.insert(header::HOST, "[::1]:8080".parse().unwrap());
        assert!(request_host_is_loopback(&headers));
        headers.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
        assert!(!request_host_is_loopback(&headers));
    }

    #[test]
    fn invalid_or_missing_host_defaults_fail_closed_shape() {
        let headers = HeaderMap::new();
        assert!(request_host_is_loopback(&headers));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "".parse().unwrap());
        assert!(request_host(&headers).is_none());
    }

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
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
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

    #[tokio::test]
    async fn http_request_authorization_surfaces_remote_admission_503_for_non_local_sessions() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-http-security-admission");
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);

        let lease =
            crate::auth_http::issue_remote_lease("remote-user", 60_000, "Remote lease")
                .expect("lease");
        let local_token = {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'local-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
                rusqlite::params!["local-http-security-session"],
            )
            .unwrap();
            drop(conn);
            crate::auth_sessions::issue_session_token(
                "local-http-security-session",
                "local-user",
                "owner",
                "browser-session-cookie",
            )
            .expect("local token")
        };

        let mut remote_headers = HeaderMap::new();
        remote_headers.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
        remote_headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", lease.token).parse().unwrap(),
        );
        let response = match authorize_http_request(&remote_headers) {
            Err(response) => response,
            Ok(_) => panic!("remote session refused without admission guard"),
        };
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            parsed["error"],
            crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE
        );

        let mut local_headers = HeaderMap::new();
        local_headers.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
        local_headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {local_token}").parse().unwrap(),
        );
        let local = authorize_http_request(&local_headers)
            .expect("local issuance bypasses remote admission")
            .expect("local session present");
        assert_eq!(local.access_origin.as_deref(), Some("local"));

        let mut unauthenticated_headers = HeaderMap::new();
        unauthenticated_headers.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
        let response = match authorize_http_request(&unauthenticated_headers) {
            Err(response) => response,
            Ok(_) => panic!("unauthenticated request rejected"),
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let release_guard = crate::remote_sessions::register_admission_guard(
            crate::remote_sessions::AdmissionGuard::new("https://account.example", || true),
        );
        let admitted = authorize_http_request(&remote_headers)
            .expect("admitted remote session")
            .expect("remote session present");
        assert_eq!(admitted.access_origin.as_deref(), Some("remote"));
        drop(release_guard);
    }

    #[test]
    fn trusted_mutation_cors_headers_match_upstream_origins() {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        headers.insert(header::ORIGIN, "synara-canary://app".parse().unwrap());
        let cors = trusted_mutation_cors_headers(&headers).expect("trusted origin");
        assert_eq!(
            cors.get("access-control-allow-origin").and_then(|v| v.to_str().ok()),
            Some("synara-canary://app")
        );
        assert_eq!(
            cors.get("access-control-allow-credentials")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        assert_eq!(
            cors.get("access-control-allow-methods")
                .and_then(|v| v.to_str().ok()),
            Some("POST, OPTIONS")
        );
        assert_eq!(
            cors.get("access-control-allow-headers")
                .and_then(|v| v.to_str().ok()),
            Some("Content-Type")
        );
        assert_eq!(cors.get("vary").and_then(|v| v.to_str().ok()), Some("Origin"));

        for raw_origin in [None, Some("null"), Some("not a url")] {
            let mut candidate = HeaderMap::new();
            candidate.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
            if let Some(raw_origin) = raw_origin {
                candidate.insert(header::ORIGIN, raw_origin.parse().unwrap());
            }
            let cors = trusted_mutation_cors_headers(&candidate).expect("empty headers");
            assert!(cors.is_empty(), "{raw_origin:?}");
        }
        for raw_origin in ["synara-beta://app", "https://example.test", "synara://evil.test"] {
            let mut candidate = HeaderMap::new();
            candidate.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
            candidate.insert(header::ORIGIN, raw_origin.parse().unwrap());
            assert!(trusted_mutation_cors_headers(&candidate).is_none(), "{raw_origin}");
        }
    }

    #[tokio::test]
    async fn mutation_authorization_applies_origin_rules_and_admission_precedence() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let _home = HomeGuard::new("synara-http-security-mutation");
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        crate::remote_sessions::set_remote_billing_enforced(true);

        let local_token = {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO auth_sessions (session_id, subject, role, method, client_user_agent, issued_at, expires_at, access_origin) VALUES (?1,'local-user','owner','browser-session-cookie',NULL,'2026-01-01T00:00:00.000Z','2099-01-01T00:00:00.000Z','local')",
                rusqlite::params!["local-mutation-session"],
            )
            .unwrap();
            drop(conn);
            crate::auth_sessions::issue_session_token(
                "local-mutation-session",
                "local-user",
                "owner",
                "browser-session-cookie",
            )
            .expect("local token")
        };
        let lease = crate::auth_http::issue_remote_lease("remote-user", 60_000, "Remote lease")
            .expect("lease");

        let bearer_headers = |token: &str, origin: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
            headers.insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            headers
        };
        let cookie_headers = |token: &str, origin: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
            headers.insert(
                header::COOKIE,
                format!("{}={token}", crate::auth_http::session_cookie_name())
                    .parse()
                    .unwrap(),
            );
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            headers
        };

        let authorized = authorize_http_mutation_request(&bearer_headers(&local_token, None))
            .expect("bearer without origin allowed")
            .expect("local session present");
        assert_eq!(
            authorized.credential_source,
            crate::auth_http::CredentialSource::Bearer
        );

        let rejected = match authorize_http_mutation_request(&cookie_headers(&local_token, None)) {
            Err(response) => response,
            Ok(_) => panic!("cookie without origin rejected"),
        };
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(rejected.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["error"], "Trusted request origin required.");

        authorize_http_mutation_request(&cookie_headers(&local_token, Some("synara://app")))
            .expect("trusted same-origin cookie allowed")
            .expect("local session present");

        for raw_origin in ["https://evil.example", "null", "not a url"] {
            for headers in [
                cookie_headers(&local_token, Some(raw_origin)),
                bearer_headers(&local_token, Some(raw_origin)),
            ] {
                let response = match authorize_http_mutation_request(&headers) {
                    Err(response) => response,
                    Ok(_) => panic!("{raw_origin} must reject"),
                };
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
            }
        }

        let mut unauthenticated_untrusted = HeaderMap::new();
        unauthenticated_untrusted.insert(header::HOST, "machine.tailnet.ts.net".parse().unwrap());
        unauthenticated_untrusted.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        let response = match authorize_http_mutation_request(&unauthenticated_untrusted) {
            Err(response) => response,
            Ok(_) => panic!("untrusted origin rejected before auth"),
        };
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        authorize_http_request(&cookie_headers(&local_token, None))
            .expect("read-only accepts absent origin")
            .expect("local session present");
        let read_only = match authorize_http_request(&cookie_headers(
            &local_token,
            Some("https://evil.example"),
        )) {
            Err(response) => response,
            Ok(_) => panic!("read-only rejects untrusted origin"),
        };
        assert_eq!(read_only.status(), StatusCode::FORBIDDEN);

        for headers in [
            cookie_headers(&lease.token, None),
            bearer_headers(&lease.token, None),
        ] {
            let response = match authorize_http_mutation_request(&headers) {
                Err(response) => response,
                Ok(_) => panic!("unadmitted remote session rejected"),
            };
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                parsed["error"],
                crate::remote_sessions::REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE
            );
        }
    }
}
