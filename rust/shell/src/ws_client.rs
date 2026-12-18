//! Blocking WS-RPC client for the native shell UI.
//!
//! Speaks the `{"_tag":"Request"|"Exit"|"Chunk", ...}` wire protocol used by
//! rust/app's native WS-RPC layer and by the relayed upstream server. One TCP
//! connection, split into a reader thread that routes frames by `requestId` to
//! per-request channels: `call` waits for `Exit`, `call_stream` also receives
//! `Chunk` values. Blocking: always drive it from a background executor, never
//! the UI thread.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tungstenite::{connect, Message, WebSocket};

/// Only an explicit rejection means the server has finished handling a failed write.
pub enum RpcFailure {
    Rejected(String),
    Unconfirmed(String),
}

impl RpcFailure {
    fn from_exit(tag: &str, exit: &Value) -> Self {
        let message = exit["message"]
            .as_str()
            .or_else(|| exit["error"].as_str())
            .or_else(|| exit["defect"].as_str())
            .or_else(|| {
                exit.pointer("/cause/0/error/message")
                    .and_then(Value::as_str)
            })
            .or_else(|| exit.pointer("/cause/0/defect").and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{tag} failed."));
        if exit["_tag"] == "Failure"
            && exit["cause"].as_array().is_some_and(|causes| {
                !causes.is_empty() && causes.iter().all(|cause| cause["_tag"] == "Fail")
            })
        {
            Self::Rejected(message)
        } else {
            Self::Unconfirmed(message)
        }
    }

    pub fn message(self) -> String {
        match self {
            Self::Rejected(message) | Self::Unconfirmed(message) => message,
        }
    }
}

pub struct Client {
    writer: Arc<Mutex<WebSocket<TcpStream>>>,
    pending: Arc<Mutex<HashMap<String, Sender<Value>>>>,
    next_id: AtomicU64,
}

fn default_ws_url(base: &str, token: &str, revision: u64, server_instance: &str) -> String {
    let base = base.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else {
        "ws://127.0.0.1:8080".to_string()
    };
    format!(
        "{ws_base}/ws?x-synara-client-build=1.0.0&x-synara-protocol-epoch=1&x-synara-protocol-revision={revision}&x-synara-server-instance={}&wsToken={}",
        urlencoding::encode(server_instance),
        urlencoding::encode(token)
    )
}

fn negotiate_ws(base: &str) -> Option<(u64, String)> {
    let base = base.trim_end_matches('/');
    let mut url = format!(
        "{base}/ws/negotiate?x-synara-client-build=1.0.0&x-synara-protocol-epoch=1&x-synara-protocol-min-revision=3&x-synara-protocol-max-revision=3"
    );
    for capability in [
        "orchestration.cursor-safe-streams",
        "orchestration.thread-detail-snapshot",
        "rpc.typed-errors",
        "git.worktree-setup-progress",
    ] {
        url.push_str("&x-synara-required-capability=");
        url.push_str(capability);
    }
    let response = ureq::AgentBuilder::new()
        .build()
        .get(&url)
        .set("Origin", base)
        .call()
        .ok()?;
    let body = response.into_json::<Value>().ok()?;
    let revision = body.get("negotiatedRevision")?.as_u64()?;
    let instance = body.get("serverInstanceId")?.as_str()?.to_string();
    Some((revision, instance))
}

/// Session cookie + backend base captured at connect time so auxiliary
/// fetches (attachment images in the transcript) carry the same auth.

pub(crate) fn same_url_origin(url: &str, base: &str) -> bool {
    let (Ok(url), Ok(base)) = (url::Url::parse(url), url::Url::parse(base)) else {
        return false;
    };
    url.scheme() == base.scheme()
        && url.host_str().map(str::to_ascii_lowercase)
            == base.host_str().map(str::to_ascii_lowercase)
        && url.port_or_known_default() == base.port_or_known_default()
}

pub static SESSION_COOKIE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
pub static BACKEND_BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

impl Client {
    /// Mint a real session cookie + ws token through the front door so relayed
    /// (non-native) RPCs authenticate like the browser does.
    fn websocket_token_for_cookie(agent: &ureq::Agent, base: &str, cookie: &str) -> Option<String> {
        agent
            .post(&format!("{base}/api/auth/ws-token"))
            .set("Origin", base)
            .set("Cookie", cookie)
            .set("Content-Type", "application/json")
            .send_string("{}")
            .ok()
            .and_then(|r| r.into_json::<serde_json::Value>().ok())
            .and_then(|v| v.get("token").and_then(|t| t.as_str()).map(str::to_owned))
    }

    fn mint_session(base: &str) -> (Option<String>, String) {
        let agent = ureq::AgentBuilder::new().build();
        // Bootstrap credentials are one-time. A reconnect inside this shell
        // process must reuse the owner session it already minted rather than
        // consuming the same credential again and failing with 401.
        if let Some(cookie) = SESSION_COOKIE.get() {
            if let Some(token) = Self::websocket_token_for_cookie(&agent, base, cookie) {
                return (Some(cookie.clone()), token);
            }
        }
        // Across shell restarts the persisted session cookie is reused like a
        // browser would (30-day sessions): bootstrapping again would consume
        // the one-time credential for nothing.
        let session_file = crate::backend::configured_home_dir()
            .join("userdata")
            .join("shell-session");
        if let Ok(persisted) = std::fs::read_to_string(&session_file) {
            let persisted = persisted.trim().to_string();
            if !persisted.is_empty() {
                if let Some(token) = Self::websocket_token_for_cookie(&agent, base, &persisted) {
                    return (Some(persisted), token);
                }
            }
        }
        // The backend seeds the owner bootstrap credential into its private
        // secret store; the desktop shell is the trusted local peer and reads
        // it from the same SYNARA_HOME rather than using a hard-coded token.
        let credential = std::env::var("SYNARA_BOOTSTRAP_CREDENTIAL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                let path = crate::backend::configured_home_dir()
                    .join("userdata")
                    .join("secrets")
                    .join("bootstrap-credential.bin");
                std::fs::read_to_string(path)
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| "rectoken".to_string());
        let bootstrap_body = json!({"credential": credential}).to_string();
        let bootstrap_resp = agent
            .post(&format!("{base}/api/auth/bootstrap"))
            .set("Origin", base)
            .set("Content-Type", "application/json")
            .send_string(&bootstrap_body);
        eprintln!(
            "ws_client: bootstrap resp err={:?}",
            bootstrap_resp.as_ref().err().map(|e| e.to_string())
        );
        let cookie = bootstrap_resp.ok().and_then(|r| {
            let all = r.all("set-cookie");
            eprintln!("ws_client: set-cookie count={}", all.len());
            all.into_iter()
                .next()
                .map(|c| c.split(';').next().unwrap_or("").to_string())
        });
        eprintln!("ws_client: cookie present={}", cookie.is_some());
        if let Some(cookie) = cookie.as_ref().filter(|c| c.contains('=')) {
            if let Some(parent) = session_file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::write(&session_file, format!("{cookie}\n")).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &session_file,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
            }
        }
        let token = cookie
            .as_ref()
            .and_then(|cookie| Self::websocket_token_for_cookie(&agent, base, cookie));
        eprintln!("ws_client: token present={}", token.is_some());
        (cookie, token.unwrap_or_else(|| "rectoken".to_string()))
    }

    pub fn connect() -> Option<Arc<Self>> {
        let base = crate::backend::active_backend_base();
        let (cookie, token) = Self::mint_session(&base);
        if let Some(c) = &cookie {
            let _ = SESSION_COOKIE.set(c.clone());
        }
        let _ = BACKEND_BASE.set(base.clone());
        let negotiated = negotiate_ws(&base);
        let url = std::env::var("SYNARA_WS").unwrap_or_else(|_| {
            let (revision, instance) = negotiated
                .clone()
                .unwrap_or_else(|| (3, "inst-1".to_string()));
            default_ws_url(&base, &token, revision, &instance)
        });
        let host = http::Uri::try_from(&url)
            .ok()
            .and_then(|u| u.authority().map(|a| a.as_str().to_string()))
            .unwrap_or_else(|| "127.0.0.1:8080".into());
        let mut req = http::Request::builder()
            .uri(&url)
            .header("Host", host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tungstenite::handshake::client::generate_key(),
            );
        if let Some(cookie) = &cookie {
            req = req.header("Cookie", cookie);
        }
        let req = match req.body(()) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ws_client: request build failed: {e}");
                return None;
            }
        };
        let (mut sock, _resp) = match connect(req) {
            Ok(ok) => ok,
            Err(e) => {
                eprintln!("ws_client: connect failed: {e}");
                return None;
            }
        };
        // Split the socket: the upgraded stream is a plain TcpStream locally;
        // a second client-role WebSocket on a cloned stream writes while the
        // original reads.
        let raw = match sock.get_mut() {
            tungstenite::stream::MaybeTlsStream::Plain(s) => match s.try_clone() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("ws_client: try_clone failed: {e}");
                    return None;
                }
            },
            _ => {
                eprintln!("ws_client: non-plain stream, cannot split");
                return None;
            }
        };
        let writer = Arc::new(Mutex::new(WebSocket::from_raw_socket(
            raw,
            tungstenite::protocol::Role::Client,
            None,
        )));
        let pending: Arc<Mutex<HashMap<String, Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = pending.clone();
        let pong_writer = writer.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let reader_alive = alive.clone();
        thread::spawn(move || {
            loop {
                match sock.read() {
                    Ok(Message::Text(text)) => {
                        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };
                        let rid = msg
                            .get("requestId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if let Some(rid) = rid {
                            if let Some(tx) = pending_reader
                                .lock()
                                .ok()
                                .and_then(|m| m.get(&rid).cloned())
                            {
                                let _ = tx.send(msg);
                            }
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        if let Ok(mut w) = pong_writer.lock() {
                            let _ = w.send(Message::Pong(p));
                        }
                    }
                    Ok(Message::Close(c)) => {
                        eprintln!("ws_client: close frame: {c:?}");
                        break;
                    }
                    Err(e) => {
                        eprintln!("ws_client: read error: {e}");
                        break;
                    }
                    Ok(_) => {}
                }
            }
            reader_alive.store(false, Ordering::Relaxed);
            // Drop every outstanding sender so blocked `call`/`call_stream`
            // receivers observe the channel closing instead of hanging
            // forever — without this the shell never learns the socket died
            // and never reconnects.
            if let Ok(mut m) = pending_reader.lock() {
                m.clear();
            }
        });
        // The upstream closes relayed sockets after ~40s of silence; the
        // browser keeps them alive with an application-level Ping frame.
        let heartbeat_writer = writer.clone();
        let heartbeat_alive = alive.clone();
        thread::spawn(move || loop {
            thread::sleep(Duration::from_secs(15));
            let frame = json!({"_tag": "Ping"});
            let ok = heartbeat_writer
                .lock()
                .map(|mut w| w.send(Message::Text(frame.to_string().into())).is_ok())
                .unwrap_or(false);
            if !ok {
                heartbeat_alive.store(false, Ordering::Relaxed);
                break;
            }
        });
        let _ = (base, cookie);
        Some(Arc::new(Self {
            writer,
            pending,
            next_id: AtomicU64::new(0),
        }))
    }

    /// Issue a Request frame; returns (request_id, receiver for its frames).
    pub fn request(&self, tag: &str, payload: Value) -> Option<(String, Receiver<Value>)> {
        // RequestId is a bigint on the wire: ids must be numeric strings.
        let id = format!(
            "{}",
            9_000_000_000u64 + self.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let (tx, rx) = channel();
        self.pending.lock().ok()?.insert(id.clone(), tx);
        let req =
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []});
        let sent = self
            .writer
            .lock()
            .ok()
            .map(|mut w| w.send(Message::Text(req.to_string().into())));
        match sent {
            Some(Ok(())) => {}
            other => {
                eprintln!("ws_client: send failed for {tag}: {other:?}");
                let _ = self.pending.lock().map(|mut m| m.remove(&id));
                return None;
            }
        }
        Some((id, rx))
    }

    /// One request -> one Success value, preserving the server's failure text.
    pub fn call_result(&self, tag: &str, payload: Value) -> Result<Option<Value>, String> {
        self.call_result_with_chunks(tag, payload, |_| {})
            .map_err(RpcFailure::message)
    }

    pub fn call_result_with_chunks(
        &self,
        tag: &str,
        payload: Value,
        on_chunk: impl FnMut(&Value),
    ) -> Result<Option<Value>, RpcFailure> {
        self.call_inner(tag, payload, on_chunk, None, Duration::from_secs(60))
    }

    pub fn call_cancellable(
        &self,
        tag: &str,
        payload: Value,
        cancel: &Receiver<()>,
    ) -> Result<Option<Value>, String> {
        self.call_inner(tag, payload, |_| {}, Some(cancel), Duration::from_secs(60))
            .map_err(RpcFailure::message)
    }

    pub(crate) fn call_bounded(&self, tag: &str, payload: Value, timeout: Duration) -> Option<Value> {
        self.call_inner(tag, payload, |_| {}, None, timeout).ok().flatten()
    }

    fn call_inner(
        &self,
        tag: &str,
        payload: Value,
        mut on_chunk: impl FnMut(&Value),
        cancel: Option<&Receiver<()>>,
        timeout: Duration,
    ) -> Result<Option<Value>, RpcFailure> {
        let Some((id, rx)) = self.request(tag, payload) else {
            return Err(RpcFailure::Unconfirmed(
                "Could not send the request.".into(),
            ));
        };
        let mut out = None;
        let mut failure = None;
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if cancel.is_some_and(|rx| rx.try_recv() != Err(std::sync::mpsc::TryRecvError::Empty)) {
                self.interrupt_stream(&id);
                return Err(RpcFailure::Unconfirmed("Cancelled".into()));
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(msg) => {
                    if msg["_tag"] == "Chunk" {
                        if let Some(values) = msg["values"].as_array() {
                            for value in values {
                                on_chunk(value);
                            }
                        }
                    }
                    if msg.get("_tag").and_then(Value::as_str) != Some("Exit") {
                        continue;
                    }
                    let exit = msg.get("exit").cloned().unwrap_or(Value::Null);
                    if exit.get("_tag").and_then(Value::as_str) == Some("Success") {
                        out = Some(exit.get("value").cloned().unwrap_or(Value::Null));
                    } else {
                        failure = Some(RpcFailure::from_exit(tag, &exit));
                    }
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => {
                    failure = Some(RpcFailure::Unconfirmed(
                        "Connection closed before the server answered.".into(),
                    ));
                    break;
                }
            }
        }
        if out.is_none()
            && failure.is_none()
            && matches!(
                tag,
                "orchestration.regenerateThreadTitle"
                    | "server.generateThreadTitle"
                    | "server.generateBranchName"
                    | "server.generateComposerPrediction"
                    | "server.generateAutomationIntent"
                    | "git.summarizeDiff"
            )
        {
            self.interrupt_stream(&id);
        } else {
            let _ = self.pending.lock().map(|mut m| m.remove(&id));
        }
        if let Some(failure) = failure {
            Err(failure)
        } else if out.is_some() {
            Ok(out)
        } else {
            Err(RpcFailure::Unconfirmed(format!("{tag} timed out.")))
        }
    }

    /// One request -> one Success value (or None on failure/timeout).
    pub fn call(&self, tag: &str, payload: Value) -> Option<Value> {
        self.call_result(tag, payload).ok().flatten()
    }

    /// One request -> Chunk values streamed to `on_chunk` until Exit.
    /// Returns (request_id, final Exit's Success value if any).
    pub fn call_stream(
        &self,
        tag: &str,
        payload: Value,
        on_chunk: impl FnMut(Vec<Value>),
    ) -> (Option<String>, Option<Value>) {
        let Some((id, rx)) = self.request(tag, payload) else {
            return (None, None);
        };
        self.read_stream(tag, id, rx, on_chunk)
    }

    pub(crate) fn interrupt_stream(&self, id: &str) {
        if self
            .pending
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id))
            .is_none()
        {
            return;
        }
        let frame = json!({"_tag":"Interrupt","requestId":id});
        if let Ok(mut writer) = self.writer.lock() {
            let _ = writer.send(Message::Text(frame.to_string().into()));
        }
    }

    pub(crate) fn stream_pending(&self, id: &str) -> bool {
        self.pending.lock().is_ok_and(|map| map.contains_key(id))
    }

    pub(crate) fn read_stream(
        &self,
        tag: &str,
        id: String,
        rx: Receiver<Value>,
        on_chunk: impl FnMut(Vec<Value>),
    ) -> (Option<String>, Option<Value>) {
        let (request, result) = self.read_stream_result(tag, id, rx, on_chunk);
        (Some(request), result.ok().flatten())
    }

    pub(crate) fn read_stream_result(
        &self,
        tag: &str,
        id: String,
        rx: Receiver<Value>,
        mut on_chunk: impl FnMut(Vec<Value>),
    ) -> (String, Result<Option<Value>, (String, String)>) {
        let mut out = Err(("disconnected".into(), format!("{tag} disconnected.")));
        loop {
            match rx.recv() {
                Ok(msg) => match msg.get("_tag").and_then(Value::as_str) {
                    Some("Chunk") => {
                        let values = msg
                            .get("values")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        if !values.is_empty() {
                            on_chunk(values);
                        }
                    }
                    Some("Exit") => {
                        let exit = msg.get("exit").cloned().unwrap_or(Value::Null);
                        if exit.get("_tag").and_then(Value::as_str) == Some("Success") {
                            out = Ok(exit.get("value").cloned());
                        } else {
                            let code = exit.pointer("/cause/0/error/code").and_then(Value::as_str)
                                .unwrap_or_default().to_owned();
                            out = Err((code, RpcFailure::from_exit(tag, &exit).message()));
                        }
                        break;
                    }
                    _ => continue,
                },
                Err(_) => break,
            }
        }
        let _ = self.pending.lock().map(|mut m| m.remove(&id));
        (id, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_typed_rejection_can_trigger_import_cleanup() {
        for cause in ["Die", "Interrupt", "Fail"] {
            let exit = json!({"_tag":"Failure","cause":[{"_tag":cause,"error":{"message":"unknown session"}}]});
            let failure = RpcFailure::from_exit("import", &exit);
            assert_eq!(matches!(failure, RpcFailure::Rejected(_)), cause == "Fail");
            assert_eq!(failure.message(), "unknown session");
        }
        assert!(matches!(
            RpcFailure::from_exit("import", &Value::Null),
            RpcFailure::Unconfirmed(_)
        ));
        let mixed = json!({"_tag":"Failure","cause":[{"_tag":"Fail"},{"_tag":"Die"}]});
        assert!(matches!(
            RpcFailure::from_exit("import", &mixed),
            RpcFailure::Unconfirmed(_)
        ));
    }

    #[test]
    fn derives_ws_url_from_http_base() {
        let url = default_ws_url("http://127.0.0.1:8091", "token.with+chars", 3, "inst-1");
        assert!(url.starts_with("ws://127.0.0.1:8091/ws?"));
        assert!(url.ends_with("wsToken=token.with%2Bchars"));
    }

    #[test]
    fn derives_wss_url_from_https_base() {
        assert!(default_ws_url("https://synara.example/", "t", 3, "inst-1")
            .starts_with("wss://synara.example/ws?"));
    }
}

#[cfg(test)]
mod origin_tests {
    use super::same_url_origin;

    #[test]
    fn backend_cookie_origin_requires_exact_match() {
        assert!(same_url_origin(
            "http://127.0.0.1:8080/a.png",
            "http://127.0.0.1:8080"
        ));
        assert!(!same_url_origin(
            "http://127.0.0.1:8080.evil.example/a.png",
            "http://127.0.0.1:8080"
        ));
        assert!(!same_url_origin(
            "http://127.0.0.1:8081/a.png",
            "http://127.0.0.1:8080"
        ));
        assert!(!same_url_origin(
            "https://127.0.0.1:8080/a.png",
            "http://127.0.0.1:8080"
        ));
    }
}
