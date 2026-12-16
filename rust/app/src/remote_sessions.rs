//! Active remote session registry, the local subset of upstream
//! remoteSessions/sessionRegistry.ts. Upstream interleaves billing policy
//! enforcement and account-mediated admission guards; neither exists in the
//! local build, so this registry keeps exactly what the owner experience
//! needs: which devices hold live sessions, since when, and the ability to
//! drop them — individually or wholesale when trust is revoked.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const HOST_SESSION_CLOSE_PROTOCOL_ERROR: u16 = 4500;
pub const HOST_SESSION_CLOSE_AUTH_FAILED: u16 = 4501;
pub const HOST_SESSION_CLOSE_REVOKED: u16 = 4503;
pub const REMOTE_SESSION_REVOKED_CLOSE_CODE: u16 = HOST_SESSION_CLOSE_REVOKED;
/// Retryable close used for service interruption and credential expiry.
pub const REMOTE_SESSION_RESTART_CLOSE_CODE: u16 = 1012;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionClose {
    pub code: u16,
    pub reason: String,
}

impl SessionClose {
    pub fn new(code: u16, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

impl PartialEq<u16> for SessionClose {
    fn eq(&self, other: &u16) -> bool {
        self.code == *other
    }
}

pub struct RemoteSession {
    pub id: String,
    pub user_id: String,
    pub device_jkt: String,
    pub started_at: String,
    pub via: String,
    sequence: u64,
    close_signal: tokio::sync::mpsc::UnboundedSender<SessionClose>,
}

fn registry() -> &'static Mutex<HashMap<String, RemoteSession>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, RemoteSession>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_sequence() -> u64 {
    static SEQUENCE: OnceLock<AtomicU64> = OnceLock::new();
    SEQUENCE
        .get_or_init(|| AtomicU64::new(0))
        .fetch_add(1, Ordering::Relaxed)
}

fn insert_session(
    device_jkt: &str,
    user_id: &str,
    via: &str,
    started_at: String,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<SessionClose>) {
    let id = crate::orchestration_engine::uuid_v4();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let session = RemoteSession {
        id: id.clone(),
        user_id: user_id.to_string(),
        device_jkt: device_jkt.to_string(),
        started_at,
        via: via.to_string(),
        sequence: next_sequence(),
        close_signal: tx,
    };
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), session);
    (id, rx)
}

/// Registers a live session and returns the removal closure's receiver half:
/// the connection task watches it for close signals. Removal is explicit via
/// `remove` when the socket ends for any reason.
pub fn add(
    device_jkt: &str,
    user_id: &str,
    via: &str,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<SessionClose>) {
    let started_at = chrono::DateTime::from_timestamp_millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    )
    .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .unwrap_or_default();
    insert_session(device_jkt, user_id, via, started_at)
}

pub fn remove(id: &str) {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
}

fn drop_where(predicate: impl Fn(&RemoteSession) -> bool, reason: &str, code: u16) {
    let drained: Vec<RemoteSession> = {
        let mut sessions = registry().lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = sessions
            .iter()
            .filter(|(_, session)| predicate(session))
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| sessions.remove(&id))
            .collect()
    };
    for session in drained {
        let _ = session.close_signal.send(SessionClose::new(code, reason));
    }
}

/// Closes every live session a device holds — the revoke path calls this so a
/// trust change reaches open sockets immediately instead of at credential
/// expiry, exactly upstream's closeDevice.
pub fn close_for_device(device_jkt: &str) {
    drop_where(
        |session| session.device_jkt == device_jkt,
        "device revoked on host",
        HOST_SESSION_CLOSE_REVOKED,
    );
}

/// Closes every live session, matching upstream's closeAll default. Repeated
/// calls are harmless.
pub fn close_all() {
    close_all_with(
        "host connectivity stopped",
        REMOTE_SESSION_RESTART_CLOSE_CODE,
    );
}

/// Closes every live session with an explicit reason and close code. Repeated
/// calls are harmless because entries leave the registry before signaling.
pub fn close_all_with(reason: &str, code: u16) {
    drop_where(|_| true, reason, code);
}

/// Ends one live session through the same close path revocation uses. Returns
/// true only when that session was live; repeated calls are idempotent.
pub fn end(session_id: &str) -> bool {
    let session = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id);
    let Some(session) = session else {
        return false;
    };
    let _ = session.close_signal.send(SessionClose::new(
        HOST_SESSION_CLOSE_REVOKED,
        "ended by host owner",
    ));
    true
}

/// Snapshot for the management surface: no close handles, just the facts.
pub fn list() -> Vec<serde_json::Value> {
    let mut rows: Vec<(String, u64, serde_json::Value)> = {
        let sessions = registry().lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .values()
            .map(|session| {
                (
                    session.started_at.clone(),
                    session.sequence,
                    serde_json::json!({
                        "id": session.id,
                        "userId": session.user_id,
                        "deviceJkt": session.device_jkt,
                        "transport": session.via,
                        "startedAt": session.started_at,
                    }),
                )
            })
            .collect()
    };
    rows.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
    rows.into_iter().map(|(_, _, row)| row).collect()
}

/// Serializes tests that touch the process-wide registry so a test that calls
/// close_all cannot race another test's live session assertions.
#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    TEST_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_codes_match_upstream_contracts() {
        assert_eq!(HOST_SESSION_CLOSE_PROTOCOL_ERROR, 4500);
        assert_eq!(HOST_SESSION_CLOSE_AUTH_FAILED, 4501);
        assert_eq!(HOST_SESSION_CLOSE_REVOKED, 4503);
        assert_eq!(REMOTE_SESSION_REVOKED_CLOSE_CODE, 4503);
        assert_eq!(REMOTE_SESSION_RESTART_CLOSE_CODE, 1012);
    }

    #[test]
    fn add_list_remove_cycle() {
        let _guard = test_lock();
        let (id, _rx) = add("jkt-1", "user-1", "direct");
        let sessions = list();
        let session = sessions.iter().find(|s| s["id"] == id).expect("listed");
        assert_eq!(session["userId"], "user-1");
        assert_eq!(session["deviceJkt"], "jkt-1");
        assert_eq!(session["transport"], "direct");
        assert!(session.get("via").is_none());
        remove(&id);
        assert!(!list().iter().any(|s| s["id"] == id));
        remove(&id);
    }

    #[test]
    fn list_sorts_sessions_by_started_at() {
        let _guard = test_lock();
        let (third_id, _third_rx) = insert_session(
            "jkt-third",
            "user-1",
            "ssh-forward",
            "2026-08-14T10:02:00.000Z".to_string(),
        );
        let (first_id, _first_rx) = insert_session(
            "jkt-first",
            "user-1",
            "direct",
            "2026-08-14T10:00:00.000Z".to_string(),
        );
        let (second_id, _second_rx) = insert_session(
            "jkt-second",
            "user-1",
            "relay",
            "2026-08-14T10:01:00.000Z".to_string(),
        );
        let ids: Vec<String> = list()
            .into_iter()
            .filter_map(|session| session["id"].as_str().map(str::to_string))
            .filter(|id| id == &first_id || id == &second_id || id == &third_id)
            .collect();
        assert_eq!(ids, vec![first_id.clone(), second_id.clone(), third_id.clone()]);
        remove(&first_id);
        remove(&second_id);
        remove(&third_id);
    }

    #[test]
    fn close_for_device_signals_only_matching() {
        let _guard = test_lock();
        let (id_a, mut rx_a) = add("jkt-match", "", "direct");
        let (_id_b, mut rx_b) = add("jkt-other", "", "direct");
        close_for_device("jkt-match");
        assert_eq!(
            rx_a.try_recv().ok(),
            Some(SessionClose::new(
                HOST_SESSION_CLOSE_REVOKED,
                "device revoked on host"
            ))
        );
        assert!(rx_b.try_recv().is_err());
        assert!(!list().iter().any(|s| s["id"] == id_a));
        assert!(list().iter().any(|s| s["deviceJkt"] == "jkt-other"));
        close_for_device("jkt-match");
        assert!(rx_a.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());
        let remaining = list()
            .into_iter()
            .find(|s| s["deviceJkt"] == "jkt-other")
            .and_then(|s| s["id"].as_str().map(str::to_string))
            .unwrap();
        remove(&remaining);
    }

    #[test]
    fn close_all_signals_every_session_and_is_idempotent() {
        let _guard = test_lock();
        let (_id_a, mut rx_a) = add("jkt-all-a", "", "direct");
        let (_id_b, mut rx_b) = add("jkt-all-b", "", "relay");
        close_all();
        let expected = SessionClose::new(
            REMOTE_SESSION_RESTART_CLOSE_CODE,
            "host connectivity stopped",
        );
        assert_eq!(rx_a.try_recv().ok(), Some(expected.clone()));
        assert_eq!(rx_b.try_recv().ok(), Some(expected));
        assert!(!list()
            .iter()
            .any(|s| matches!(s["deviceJkt"].as_str(), Some("jkt-all-a" | "jkt-all-b"))));
        close_all();
        assert!(rx_a.try_recv().is_err());
    }

    #[test]
    fn close_all_with_keeps_revocation_reason_and_code() {
        let _guard = test_lock();
        let (_id, mut rx) = add("jkt-disabled", "", "direct");
        close_all_with("remote access disabled", HOST_SESSION_CLOSE_REVOKED);
        assert_eq!(
            rx.try_recv().ok(),
            Some(SessionClose::new(
                HOST_SESSION_CLOSE_REVOKED,
                "remote access disabled"
            ))
        );
        assert!(!list().iter().any(|s| s["deviceJkt"] == "jkt-disabled"));
    }

    #[test]
    fn end_closes_one_session_with_owner_reason_and_is_idempotent() {
        let _guard = test_lock();
        let (first_id, mut first_rx) = add("jkt-end-first", "user-1", "relay");
        let (second_id, mut second_rx) = add("jkt-end-second", "user-1", "direct");
        assert!(end(&first_id));
        assert_eq!(
            first_rx.try_recv().ok(),
            Some(SessionClose::new(
                HOST_SESSION_CLOSE_REVOKED,
                "ended by host owner"
            ))
        );
        assert!(!list().iter().any(|s| s["id"] == first_id));
        assert!(list().iter().any(|s| s["id"] == second_id));
        assert!(second_rx.try_recv().is_err());
        assert!(!end(&first_id));
        assert!(!end("missing-session"));
        assert!(first_rx.try_recv().is_err());
        remove(&second_id);
    }
}
