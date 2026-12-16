//! Active remote session registry, the local subset of upstream
//! remoteSessions/sessionRegistry.ts. Upstream interleaves billing policy
//! enforcement and account-mediated admission guards; neither exists in the
//! local build, so this registry keeps exactly what the owner experience
//! needs: which devices hold live sessions, since when, and the ability to
//! drop them — individually or wholesale when trust is revoked.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

pub const HOST_SESSION_CLOSE_REVOKED: u16 = 4403;

pub struct RemoteSession {
    pub id: String,
    pub user_id: String,
    pub device_jkt: String,
    pub started_at: String,
    pub via: String,
    close_signal: tokio::sync::mpsc::UnboundedSender<u16>,
}

fn registry() -> &'static Mutex<HashMap<String, RemoteSession>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, RemoteSession>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers a live session and returns the removal closure's receiver half:
/// the connection task watches it for close signals. Removal is explicit via
/// `remove` when the socket ends for any reason.
pub fn add(
    device_jkt: &str,
    user_id: &str,
    via: &str,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<u16>) {
    let id = crate::orchestration_engine::uuid_v4();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let started_at = chrono::DateTime::from_timestamp_millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    )
    .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .unwrap_or_default();
    let session = RemoteSession {
        id: id.clone(),
        user_id: user_id.to_string(),
        device_jkt: device_jkt.to_string(),
        started_at,
        via: via.to_string(),
        close_signal: tx,
    };
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id.clone(), session);
    (id, rx)
}

pub fn remove(id: &str) {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
}

/// Closes every live session a device holds — the revoke path calls this so a
/// trust change reaches open sockets immediately instead of at credential
/// expiry, exactly upstream's closeDevice.
pub fn close_for_device(device_jkt: &str) {
    let mut sessions = registry().lock().unwrap_or_else(|e| e.into_inner());
    let ids: Vec<String> = sessions
        .iter()
        .filter(|(_, session)| session.device_jkt == device_jkt)
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        if let Some(session) = sessions.remove(&id) {
            let _ = session.close_signal.send(HOST_SESSION_CLOSE_REVOKED);
        }
    }
}

/// Closes every live session, matching upstream's closeAll. Repeated calls
/// are harmless.
pub fn close_all() {
    let mut sessions = registry().lock().unwrap_or_else(|e| e.into_inner());
    let drained: Vec<RemoteSession> = sessions.drain().map(|(_, session)| session).collect();
    for session in drained {
        let _ = session.close_signal.send(HOST_SESSION_CLOSE_REVOKED);
    }
}

/// Snapshot for the management surface: no close handles, just the facts.
pub fn list() -> Vec<serde_json::Value> {
    registry()
        .lock()
        .unwrap()
        .values()
        .map(|session| {
            serde_json::json!({
                "id": session.id,
                "userId": session.user_id,
                "deviceJkt": session.device_jkt,
                "startedAt": session.started_at,
                "via": session.via,
            })
        })
        .collect()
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
    fn add_list_remove_cycle() {
        let _guard = test_lock();
        let (id, _rx) = add("jkt-1", "user-1", "direct");
        let sessions = list();
        assert!(sessions.iter().any(|s| s["id"] == id));
        remove(&id);
        assert!(!list().iter().any(|s| s["id"] == id));
        remove(&id);
    }

    #[test]
    fn close_for_device_signals_only_matching() {
        let _guard = test_lock();
        let (_id_a, mut rx_a) = add("jkt-match", "", "direct");
        let (_id_b, mut rx_b) = add("jkt-other", "", "direct");
        close_for_device("jkt-match");
        assert_eq!(rx_a.try_recv().ok(), Some(HOST_SESSION_CLOSE_REVOKED));
        assert!(rx_b.try_recv().is_err());
        assert!(!list().iter().any(|s| s["deviceJkt"] == "jkt-match"));
        assert!(list().iter().any(|s| s["deviceJkt"] == "jkt-other"));
        close_for_device("jkt-match");
        assert_eq!(rx_b.try_recv().ok(), None);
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
        assert_eq!(rx_a.try_recv().ok(), Some(HOST_SESSION_CLOSE_REVOKED));
        assert_eq!(rx_b.try_recv().ok(), Some(HOST_SESSION_CLOSE_REVOKED));
        assert!(!list()
            .iter()
            .any(|s| matches!(s["deviceJkt"].as_str(), Some("jkt-all-a" | "jkt-all-b"))));
        close_all();
        assert!(rx_a.try_recv().is_err());
    }
}
