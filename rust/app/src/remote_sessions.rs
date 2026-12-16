//! Active remote session registry, the local subset of upstream
//! remoteSessions/sessionRegistry.ts. Upstream also gates admission on a
//! commercial-policy flag, a global deployment billing policy, an
//! account-mediated admission guard, and controller-attested SSH admission;
//! this port keeps those admission semantics, including legacy HTTP/WebSocket
//! connection registration and enforcement. The registry owns which devices
//! hold live sessions, since when, until when, and the ability to drop them —
//! individually, at credential expiry, or wholesale when trust, authorization,
//! or billing policy changes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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
    pub expires_at_seconds: u64,
    pub via: String,
    sequence: u64,
    close_signal: tokio::sync::mpsc::UnboundedSender<SessionClose>,
}

/// The authorization-relevant fields of upstream's HostAuthorizationSnapshot.
/// Durable device trust still owns admission of every new connection; this
/// snapshot only revalidates live sessions against the current account state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationSnapshot {
    pub discoverable: bool,
    pub owner_user_id: String,
    pub owner_in_org: bool,
    pub revoked_device_jkts: Vec<String>,
}

type GuardAvailable = Arc<dyn Fn() -> bool + Send + Sync>;
type GuardPrepare = Arc<dyn Fn() + Send + Sync>;

/// The paid admission guard upstream registers at host connectivity: the
/// account authority it speaks for, whether a paid lease currently admits a
/// remote session, and the freshness read admission should wait on first.
#[derive(Clone)]
pub struct AdmissionGuard {
    pub authority: String,
    pub available: GuardAvailable,
    pub prepare: Option<GuardPrepare>,
}

impl AdmissionGuard {
    pub fn new(
        authority: impl Into<String>,
        available: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            authority: authority.into(),
            available: Arc::new(available),
            prepare: None,
        }
    }

    pub fn with_prepare(mut self, prepare: impl Fn() + Send + Sync + 'static) -> Self {
        self.prepare = Some(Arc::new(prepare));
        self
    }
}

/// The deployment-wide public billing policy registered by the policy poller:
/// the account authority it speaks for, whether it currently enforces paid
/// access, and the freshness read a policy-only decision waits on.
#[derive(Clone)]
pub struct GlobalBillingPolicy {
    pub authority: String,
    pub enforced: GuardAvailable,
    pub ensure_fresh: Option<GuardPrepare>,
}

impl GlobalBillingPolicy {
    pub fn new(
        authority: impl Into<String>,
        enforced: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            authority: authority.into(),
            enforced: Arc::new(enforced),
            ensure_fresh: None,
        }
    }

    pub fn with_ensure_fresh(mut self, ensure_fresh: impl Fn() + Send + Sync + 'static) -> Self {
        self.ensure_fresh = Some(Arc::new(ensure_fresh));
        self
    }
}

#[derive(Default)]
struct RemoteAdmissionState {
    remote_billing_enforced: bool,
    billing_policy_revision: u64,
    next_guard_id: u64,
    admission_guard: Option<(u64, AdmissionGuard)>,
    global_billing_policy: Option<(u64, GlobalBillingPolicy)>,
    next_policy_id: u64,
    controller_attested: usize,
}

fn remote_admission_state() -> &'static Mutex<RemoteAdmissionState> {
    static STATE: OnceLock<Mutex<RemoteAdmissionState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RemoteAdmissionState::default()))
}

fn admission_state() -> std::sync::MutexGuard<'static, RemoteAdmissionState> {
    remote_admission_state()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

/// Only an authenticated account answer establishes commercial enforcement.
/// New proof bumps the revision even when its boolean value is unchanged.
pub fn set_remote_billing_enforced(enforced: bool) {
    let mut state = admission_state();
    state.billing_policy_revision = state.billing_policy_revision.wrapping_add(1);
    state.remote_billing_enforced = enforced;
}

fn policy_enforced(policy: &GlobalBillingPolicy) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (policy.enforced)())).unwrap_or(false)
}

pub fn remote_billing_enforced() -> bool {
    let (enforced, policy) = {
        let state = admission_state();
        (
            state.remote_billing_enforced,
            state
                .global_billing_policy
                .as_ref()
                .map(|(_, policy)| policy.clone()),
        )
    };
    enforced || policy.as_ref().is_some_and(policy_enforced)
}

pub fn billing_policy_revision() -> u64 {
    admission_state().billing_policy_revision
}

pub struct AdmissionGuardRelease {
    id: u64,
}

impl Drop for AdmissionGuardRelease {
    fn drop(&mut self) {
        let cleared = {
            let mut state = admission_state();
            if state
                .admission_guard
                .as_ref()
                .is_some_and(|(id, _)| *id == self.id)
            {
                state.admission_guard = None;
                true
            } else {
                false
            }
        };
        if cleared && remote_billing_enforced() {
            close_legacy_connections();
        }
    }
}

pub fn register_admission_guard(guard: AdmissionGuard) -> AdmissionGuardRelease {
    let mut state = admission_state();
    let id = state.next_guard_id;
    state.next_guard_id = state.next_guard_id.wrapping_add(1);
    state.admission_guard = Some((id, guard));
    AdmissionGuardRelease { id }
}

pub struct GlobalBillingPolicyRelease {
    id: u64,
}

impl Drop for GlobalBillingPolicyRelease {
    fn drop(&mut self) {
        let (flag, policy) = {
            let mut state = admission_state();
            if !state
                .global_billing_policy
                .as_ref()
                .is_some_and(|(id, _)| *id == self.id)
            {
                return;
            }
            let (_, policy) = state.global_billing_policy.take().unwrap();
            (state.remote_billing_enforced, policy)
        };
        let enforced = flag || policy_enforced(&policy);
        if enforced {
            set_remote_billing_enforced(true);
            close_all_with(
                "Remote authorization unavailable",
                REMOTE_SESSION_RESTART_CLOSE_CODE,
            );
        }
    }
}

pub fn register_global_billing_policy(policy: GlobalBillingPolicy) -> GlobalBillingPolicyRelease {
    let mut state = admission_state();
    let id = state.next_policy_id;
    state.next_policy_id = state.next_policy_id.wrapping_add(1);
    state.global_billing_policy = Some((id, policy));
    GlobalBillingPolicyRelease { id }
}

/// A desktop-managed SSH host has no account link: its controlling desktop
/// checks Alto before each SSH session. Only the SSH-trusted ingress registers
/// this, and only on a host that runs no Remote v2 ingress.
pub struct ControllerAttestedAdmissionRelease {
    active: bool,
}

impl ControllerAttestedAdmissionRelease {
    /// Idempotent release, matching upstream's returned unsubscribe closure.
    pub fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = admission_state();
        state.controller_attested = state.controller_attested.saturating_sub(1);
    }
}

impl Drop for ControllerAttestedAdmissionRelease {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn register_controller_attested_admission() -> ControllerAttestedAdmissionRelease {
    let mut state = admission_state();
    state.controller_attested = state.controller_attested.saturating_add(1);
    ControllerAttestedAdmissionRelease { active: true }
}

/// Billing enforcement is only effective when the current admission guard
/// admits a paid lease for the registered deployment authority, unless a
/// controller-attested ingress is active.
pub fn can_admit_remote_session() -> bool {
    let (controller_attested, enforced, guard, policy_authority) = {
        let state = admission_state();
        (
            state.controller_attested,
            state.remote_billing_enforced,
            state
                .admission_guard
                .as_ref()
                .map(|(_, guard)| guard.clone()),
            state
                .global_billing_policy
                .as_ref()
                .map(|(_, policy)| (policy.authority.clone(), policy.clone())),
        )
    };
    if controller_attested > 0 {
        return true;
    }
    let enforced = enforced
        || policy_authority
            .as_ref()
            .is_some_and(|(_, policy)| policy_enforced(policy));
    if !enforced {
        return true;
    }
    let Some(guard) = guard else {
        return false;
    };
    if let Some((authority, _)) = policy_authority {
        if guard.authority != authority {
            return false;
        }
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (guard.available)()))
        .unwrap_or(false)
}

/// Waits for any admission freshness read before a remote session or socket is
/// admitted; it never rejects. Callers release the registry lock before
/// invoking the closure so the poller can report policy changes safely.
pub fn prepare_remote_admission() {
    let prepare = {
        let state = admission_state();
        state
            .admission_guard
            .as_ref()
            .and_then(|(_, guard)| guard.prepare.clone())
    };
    if let Some(prepare) = prepare {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare()));
    }
    prepare_billing_policy();
}

/// Waits for the deployment billing policy's freshness read before a decision
/// that can only be answered by that policy; it never rejects.
pub fn prepare_billing_policy() {
    let ensure_fresh = {
        let state = admission_state();
        state
            .global_billing_policy
            .as_ref()
            .and_then(|(_, policy)| policy.ensure_fresh.clone())
    };
    if let Some(ensure_fresh) = ensure_fresh {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ensure_fresh()));
    }
}

pub const REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE: &str = "Remote authorization unavailable.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteSessionAdmissionRefused;

/// A verified session is local only when its trusted issuance recorded that
/// fact. Every other verified session waits on admission freshness and must be
/// currently admissible; local sessions never wait on the account service.
pub fn require_remote_session_admission(
    access_origin: Option<&str>,
) -> Result<(), RemoteSessionAdmissionRefused> {
    if access_origin == Some("local") {
        return Ok(());
    }
    prepare_remote_admission();
    if can_admit_remote_session() {
        Ok(())
    } else {
        Err(RemoteSessionAdmissionRefused)
    }
}

type LegacyClose = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct LegacyConnectionRegistry {
    next_id: u64,
    connections: BTreeMap<u64, LegacyClose>,
}

fn legacy_connection_registry() -> &'static Mutex<LegacyConnectionRegistry> {
    static REGISTRY: OnceLock<Mutex<LegacyConnectionRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(LegacyConnectionRegistry::default()))
}

/// Ownership handle for one registered legacy connection. Dropping or
/// unregistering it removes only that registration; it never invokes the close
/// callback.
pub struct LegacyConnectionRegistration {
    id: Option<u64>,
}

impl LegacyConnectionRegistration {
    pub fn unregister(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        legacy_connection_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .connections
            .remove(&id);
    }
}

impl Drop for LegacyConnectionRegistration {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Registers one legacy HTTP/WebSocket connection, whose close callback pauses
/// the stream on admission loss. Admission is refused before registration when
/// the current policy does not admit a remote session; a refused callback is
/// neither stored nor notified. Returning the handle mirrors upstream's
/// unsubscribe closure.
pub fn register_legacy_connection(
    close: impl Fn() + Send + Sync + 'static,
) -> Option<LegacyConnectionRegistration> {
    if !can_admit_remote_session() {
        return None;
    }
    let id = {
        let mut registry = legacy_connection_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let id = registry.next_id;
        registry.next_id = registry.next_id.wrapping_add(1);
        registry.connections.insert(id, Arc::new(close));
        id
    };
    notify_connection_opened();
    Some(LegacyConnectionRegistration { id: Some(id) })
}

/// Upstream `runWithRemoteAdmission`'s registration step: prepare admission
/// freshness first, then attempt registration. The caller releases the returned
/// handle when its connection ends.
pub fn admit_legacy_connection(
    close: impl Fn() + Send + Sync + 'static,
) -> Option<LegacyConnectionRegistration> {
    prepare_remote_admission();
    register_legacy_connection(close)
}

/// Closes every registered legacy connection, removing each from the registry
/// before invoking its close callback so reentrant unregister or close calls are
/// harmless. The registry lock is released before any callback runs.
fn close_legacy_connections() {
    let drained: Vec<LegacyClose> = {
        let mut registry = legacy_connection_registry()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut registry.connections)
            .into_values()
            .collect()
    };
    for close in drained {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| close()));
    }
}

/// Whether any remote session or legacy connection is live: what a policy
/// change or revocation must reach in time.
pub fn remote_connections_open() -> bool {
    if !registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_empty()
    {
        return true;
    }
    !legacy_connection_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .connections
        .is_empty()
}

#[cfg(test)]
pub(crate) fn reset_remote_admission_for_test() {
    let mut state = admission_state();
    *state = RemoteAdmissionState::default();
    legacy_connection_registry()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .connections
        .clear();
}

#[cfg(test)]
pub(crate) struct RemoteAdmissionResetGuard;

#[cfg(test)]
impl RemoteAdmissionResetGuard {
    pub(crate) fn new() -> Self {
        reset_remote_admission_for_test();
        Self
    }
}

#[cfg(test)]
impl Drop for RemoteAdmissionResetGuard {
    fn drop(&mut self) {
        reset_remote_admission_for_test();
    }
}

type ConnectionOpenedListener = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct ConnectionOpenedRegistry {
    next_id: u64,
    listeners: HashMap<u64, ConnectionOpenedListener>,
}

fn connection_opened_registry() -> &'static Mutex<ConnectionOpenedRegistry> {
    static REGISTRY: OnceLock<Mutex<ConnectionOpenedRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(ConnectionOpenedRegistry::default()))
}

/// Subscription to the session-opened event, the local counterpart of
/// upstream `onRemoteConnectionOpened`. Dropping it unregisters the listener.
pub struct ConnectionOpenedSubscription {
    id: u64,
}

impl Drop for ConnectionOpenedSubscription {
    fn drop(&mut self) {
        let mut registry = connection_opened_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        registry.listeners.remove(&self.id);
    }
}

/// Runs on every new session registration; returns the unsubscribe guard.
pub fn on_connection_opened(
    listener: impl Fn() + Send + Sync + 'static,
) -> ConnectionOpenedSubscription {
    let mut registry = connection_opened_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let id = registry.next_id;
    registry.next_id = registry.next_id.wrapping_add(1);
    registry.listeners.insert(id, Arc::new(listener));
    ConnectionOpenedSubscription { id }
}

fn notify_connection_opened() {
    let listeners: Vec<ConnectionOpenedListener> = {
        let registry = connection_opened_registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        registry.listeners.values().cloned().collect()
    };
    for listener in listeners {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener()));
    }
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
    expires_at_seconds: u64,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<SessionClose>) {
    let id = crate::orchestration_engine::uuid_v4();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let session = RemoteSession {
        id: id.clone(),
        user_id: user_id.to_string(),
        device_jkt: device_jkt.to_string(),
        started_at,
        expires_at_seconds,
        via: via.to_string(),
        sequence: next_sequence(),
        close_signal: tx,
    };
    {
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), session);
    }
    notify_connection_opened();
    (id, rx)
}

/// Registers a live session and returns the removal closure's receiver half:
/// the connection task watches it for close signals. Removal is explicit via
/// `remove` when the socket ends for any reason; `expires_at_seconds` is the
/// credential expiry that `drop_expired` enforces.
pub fn add(
    device_jkt: &str,
    user_id: &str,
    via: &str,
    expires_at_seconds: u64,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<SessionClose>) {
    let started_at = chrono::DateTime::from_timestamp_millis(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0),
    )
    .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .unwrap_or_default();
    insert_session(device_jkt, user_id, via, started_at, expires_at_seconds)
}

fn unix_now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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

/// Closes every live session with an explicit reason and close code, plus every
/// legacy connection while billing enforcement is active. Repeated calls are
/// harmless because entries leave the registry before signaling.
pub fn close_all_with(reason: &str, code: u16) {
    drop_where(|_| true, reason, code);
    if remote_billing_enforced() {
        close_legacy_connections();
    }
}

/// Revalidates live sessions against the current account authorization
/// snapshot. Revoked devices drop first ("device revoked"), so a session that
/// is both revoked and no longer the owner reports the device revocation;
/// then, when the host lost discoverability or its owner left the org, every
/// session not owned by the host owner drops ("host authorization changed").
#[allow(dead_code)]
pub fn reverify(authorization: &AuthorizationSnapshot) {
    if !authorization.revoked_device_jkts.is_empty() {
        let revoked: HashSet<&str> = authorization
            .revoked_device_jkts
            .iter()
            .map(String::as_str)
            .collect();
        drop_where(
            |session| revoked.contains(session.device_jkt.as_str()),
            "device revoked",
            REMOTE_SESSION_REVOKED_CLOSE_CODE,
        );
    }
    if !authorization.discoverable || !authorization.owner_in_org {
        drop_where(
            |session| session.user_id != authorization.owner_user_id,
            "host authorization changed",
            REMOTE_SESSION_REVOKED_CLOSE_CODE,
        );
    }
}

/// Drops every session whose credential reached expiry. The close is the
/// retryable 1012 code, matching upstream dropExpired.
pub fn drop_expired(now_seconds: u64) {
    drop_where(
        |session| session.expires_at_seconds <= now_seconds,
        "credential expired",
        REMOTE_SESSION_RESTART_CLOSE_CODE,
    );
}

/// Expiry sweep defaulting to the current clock, matching upstream's
/// dropExpired(nowSeconds = floor(Date.now() / 1000)).
pub fn drop_expired_now() {
    drop_expired(unix_now_seconds());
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
        let (id, _rx) = add("jkt-1", "user-1", "direct", u64::MAX);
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
    fn connection_opened_listeners_fire_on_add_and_unregister_on_drop() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let _guard = test_lock();
        let calls = Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        let subscription = on_connection_opened(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (first, _first_rx) = add("jkt-opened-1", "user-1", "direct", u64::MAX);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        remove(&first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (second, _second_rx) = add("jkt-opened-2", "user-1", "direct", u64::MAX);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(subscription);
        let (third, _third_rx) = add("jkt-opened-3", "user-1", "direct", u64::MAX);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        remove(&second);
        remove(&third);
    }

    #[test]
    fn list_sorts_sessions_by_started_at() {
        let _guard = test_lock();
        let (third_id, _third_rx) = insert_session(
            "jkt-third",
            "user-1",
            "ssh-forward",
            "2026-08-14T10:02:00.000Z".to_string(),
            u64::MAX,
        );
        let (first_id, _first_rx) = insert_session(
            "jkt-first",
            "user-1",
            "direct",
            "2026-08-14T10:00:00.000Z".to_string(),
            u64::MAX,
        );
        let (second_id, _second_rx) = insert_session(
            "jkt-second",
            "user-1",
            "relay",
            "2026-08-14T10:01:00.000Z".to_string(),
            u64::MAX,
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
        let (id_a, mut rx_a) = add("jkt-match", "", "direct", u64::MAX);
        let (_id_b, mut rx_b) = add("jkt-other", "", "direct", u64::MAX);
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
        let (_id_a, mut rx_a) = add("jkt-all-a", "", "direct", u64::MAX);
        let (_id_b, mut rx_b) = add("jkt-all-b", "", "relay", u64::MAX);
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
        let (_id, mut rx) = add("jkt-disabled", "", "direct", u64::MAX);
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
        let (first_id, mut first_rx) = add("jkt-end-first", "user-1", "relay", u64::MAX);
        let (second_id, mut second_rx) = add("jkt-end-second", "user-1", "direct", u64::MAX);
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

    #[test]
    fn reverify_drops_revoked_devices_then_non_owners_when_discoverability_off() {
        let _guard = test_lock();
        let (owner_id, mut owner_rx) = add("owner-key", "owner", "direct", u64::MAX);
        let (member_id, mut member_rx) = add("revoked-key", "member", "relay", u64::MAX);
        let (other_id, mut other_rx) =
            add("other-key", "other-member", "ssh-forward", u64::MAX);
        reverify(&AuthorizationSnapshot {
            discoverable: true,
            owner_user_id: "owner".to_string(),
            owner_in_org: true,
            revoked_device_jkts: vec!["revoked-key".to_string()],
        });
        assert_eq!(
            member_rx.try_recv().ok(),
            Some(SessionClose::new(
                REMOTE_SESSION_REVOKED_CLOSE_CODE,
                "device revoked"
            ))
        );
        assert!(owner_rx.try_recv().is_err());
        assert!(other_rx.try_recv().is_err());
        assert!(!list().iter().any(|s| s["id"] == member_id));
        assert!(list().iter().any(|s| s["id"] == owner_id));
        assert!(list().iter().any(|s| s["id"] == other_id));

        let discoverability_off = AuthorizationSnapshot {
            discoverable: false,
            owner_user_id: "owner".to_string(),
            owner_in_org: true,
            revoked_device_jkts: vec!["revoked-key".to_string()],
        };
        reverify(&discoverability_off);
        assert_eq!(
            other_rx.try_recv().ok(),
            Some(SessionClose::new(
                REMOTE_SESSION_REVOKED_CLOSE_CODE,
                "host authorization changed"
            ))
        );
        assert!(owner_rx.try_recv().is_err());
        assert!(member_rx.try_recv().is_err());
        assert!(!list().iter().any(|s| s["id"] == other_id));
        assert!(list().iter().any(|s| s["id"] == owner_id));

        reverify(&discoverability_off);
        assert!(owner_rx.try_recv().is_err());
        assert!(other_rx.try_recv().is_err());
        remove(&owner_id);
    }

    #[test]
    fn reverify_drops_non_owner_sessions_when_owner_left_org() {
        let _guard = test_lock();
        let (owner_id, mut owner_rx) = add("org-owner-key", "owner", "direct", u64::MAX);
        let (member_id, mut member_rx) = add("org-member-key", "member", "relay", u64::MAX);
        reverify(&AuthorizationSnapshot {
            discoverable: true,
            owner_user_id: "owner".to_string(),
            owner_in_org: false,
            revoked_device_jkts: Vec::new(),
        });
        assert_eq!(
            member_rx.try_recv().ok(),
            Some(SessionClose::new(
                REMOTE_SESSION_REVOKED_CLOSE_CODE,
                "host authorization changed"
            ))
        );
        assert!(owner_rx.try_recv().is_err());
        assert!(!list().iter().any(|s| s["id"] == member_id));
        assert!(list().iter().any(|s| s["id"] == owner_id));
        remove(&owner_id);
    }

    #[test]
    fn reverify_revoked_device_reason_precedes_authorization_change() {
        let _guard = test_lock();
        let (_id, mut rx) = add("both-key", "member", "relay", u64::MAX);
        reverify(&AuthorizationSnapshot {
            discoverable: false,
            owner_user_id: "owner".to_string(),
            owner_in_org: true,
            revoked_device_jkts: vec!["both-key".to_string()],
        });
        assert_eq!(
            rx.try_recv().ok(),
            Some(SessionClose::new(
                REMOTE_SESSION_REVOKED_CLOSE_CODE,
                "device revoked"
            ))
        );
        assert!(!list().iter().any(|s| s["deviceJkt"] == "both-key"));
    }

    #[test]
    fn drop_expired_closes_boundary_with_retryable_code_and_keeps_unexpired() {
        let _guard = test_lock();
        let now = 1_900_000_000u64;
        let (expired_id, mut expired_rx) = add("jkt-expired", "user-1", "direct", now - 1);
        let (boundary_id, mut boundary_rx) = add("jkt-boundary", "user-1", "relay", now);
        let (live_id, mut live_rx) = add("jkt-live", "user-1", "ssh-forward", now + 1);
        drop_expired(now);
        let expected =
            SessionClose::new(REMOTE_SESSION_RESTART_CLOSE_CODE, "credential expired");
        assert_eq!(expired_rx.try_recv().ok(), Some(expected.clone()));
        assert_eq!(boundary_rx.try_recv().ok(), Some(expected));
        assert!(live_rx.try_recv().is_err());
        assert!(!list()
            .iter()
            .any(|s| s["id"] == expired_id || s["id"] == boundary_id));
        assert!(list().iter().any(|s| s["id"] == live_id));

        drop_expired(now);
        assert!(expired_rx.try_recv().is_err());
        assert!(boundary_rx.try_recv().is_err());
        assert!(live_rx.try_recv().is_err());
        assert!(list().iter().any(|s| s["id"] == live_id));
        remove(&live_id);
    }

    #[test]
    fn drop_expired_now_uses_the_current_clock() {
        let _guard = test_lock();
        let (id, mut rx) = add("jkt-old", "user-1", "direct", 1);
        drop_expired_now();
        assert_eq!(
            rx.try_recv().ok(),
            Some(SessionClose::new(
                REMOTE_SESSION_RESTART_CLOSE_CODE,
                "credential expired"
            ))
        );
        assert!(!list().iter().any(|s| s["id"] == id));
    }

    #[test]
    fn billing_enforcement_requires_the_current_admission_guard() {
        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        let release = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || false,
        ));
        assert!(can_admit_remote_session());
        set_remote_billing_enforced(true);
        assert!(!can_admit_remote_session());
        drop(release);
        set_remote_billing_enforced(false);
        assert!(can_admit_remote_session());
    }

    #[test]
    fn replacing_and_releasing_an_admission_guard_only_clears_its_own_registration() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        let release_old = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || false,
        ));
        let available = Arc::new(AtomicBool::new(true));
        let flag = available.clone();
        let release_new = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            move || flag.load(Ordering::SeqCst),
        ));
        drop(release_old);
        assert!(can_admit_remote_session());
        available.store(false, Ordering::SeqCst);
        assert!(!can_admit_remote_session());
        drop(release_new);
        assert!(!can_admit_remote_session());
        let _recovered = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || true,
        ));
        assert!(can_admit_remote_session());
    }

    #[test]
    fn prepare_remote_admission_runs_the_registered_prepare_and_swallows_panics() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        let calls = Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        let release = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || true,
        )
        .with_prepare(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        prepare_remote_admission();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(release);

        let _panicking = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || true,
        )
        .with_prepare(|| panic!("admission prepare failure")));
        prepare_remote_admission();
    }

    #[test]
    fn billing_policy_revision_changes_with_every_authenticated_decision() {
        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        let before = billing_policy_revision();
        set_remote_billing_enforced(false);
        assert_eq!(billing_policy_revision(), before.wrapping_add(1));
        set_remote_billing_enforced(false);
        assert_eq!(billing_policy_revision(), before.wrapping_add(2));
    }

    #[test]
    fn legacy_connections_remain_open_while_billing_enforcement_is_off() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        let release = register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("unenforced admission allows a legacy connection");
        assert!(remote_connections_open());
        let guard_release = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || false,
        ));
        close_all_with(
            "Remote authorization unavailable",
            REMOTE_SESSION_RESTART_CLOSE_CODE,
        );
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        drop(guard_release);
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        assert!(remote_connections_open());
        assert!(can_admit_remote_session());
        assert!(list().is_empty());
        drop(release);
        assert!(!remote_connections_open());
    }

    #[test]
    fn enforced_legacy_admission_follows_guard_replacement_and_release() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        let close = |closed: &Arc<AtomicUsize>| {
            let closed = closed.clone();
            move || {
                closed.fetch_add(1, Ordering::SeqCst);
            }
        };
        let closed = Arc::new(AtomicUsize::new(0));
        assert!(!can_admit_remote_session());
        assert!(register_legacy_connection(close(&closed)).is_none());

        let release_old_guard = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || true,
        ));
        let registered = register_legacy_connection(close(&closed));
        assert!(registered.is_some());
        let available = Arc::new(AtomicBool::new(true));
        let flag = available.clone();
        let release_guard = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            move || flag.load(Ordering::SeqCst),
        ));
        drop(release_old_guard);
        assert!(can_admit_remote_session());
        assert_eq!(closed.load(Ordering::SeqCst), 0);

        available.store(false, Ordering::SeqCst);
        assert!(!can_admit_remote_session());
        assert!(register_legacy_connection(close(&closed)).is_none());
        close_all_with(
            "Remote authorization unavailable",
            REMOTE_SESSION_RESTART_CLOSE_CODE,
        );
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(!remote_connections_open());
        drop(release_guard);
        assert!(!can_admit_remote_session());

        let recovered = Arc::new(AtomicUsize::new(0));
        let recovered_guard = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || true,
        ));
        let recovered_registration = register_legacy_connection(close(&recovered));
        assert!(recovered_registration.is_some());
        assert!(remote_connections_open());
        drop(recovered_guard);
        assert_eq!(recovered.load(Ordering::SeqCst), 1);
        // A stale handle dropped after enforcement closed it never invokes the callback.
        drop(registered);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        drop(recovered_registration);
        assert_eq!(recovered.load(Ordering::SeqCst), 1);
        assert!(!can_admit_remote_session());
        assert!(list().is_empty());
        assert!(!remote_connections_open());
    }

    #[test]
    fn legacy_registration_refuses_before_storage_and_unregister_skips_close_callback() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        let closed = Arc::new(AtomicUsize::new(0));
        let listeners = Arc::new(AtomicUsize::new(0));
        let listener_counter = listeners.clone();
        let subscription = on_connection_opened(move || {
            listener_counter.fetch_add(1, Ordering::SeqCst);
        });

        let counter = closed.clone();
        assert!(register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .is_none());
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        assert_eq!(listeners.load(Ordering::SeqCst), 0);
        assert!(!remote_connections_open());

        set_remote_billing_enforced(false);
        let counter = closed.clone();
        let mut registration = register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("unenforced registration");
        assert_eq!(listeners.load(Ordering::SeqCst), 1);
        assert!(remote_connections_open());
        registration.unregister();
        registration.unregister();
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        assert!(!remote_connections_open());

        let counter = closed.clone();
        let second = register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("second registration");
        assert_eq!(listeners.load(Ordering::SeqCst), 2);
        drop(second);
        assert_eq!(closed.load(Ordering::SeqCst), 0);
        assert!(!remote_connections_open());

        drop(subscription);
        let counter = closed.clone();
        let third = register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("third registration");
        assert_eq!(listeners.load(Ordering::SeqCst), 2);
        drop(third);
    }

    #[test]
    fn close_all_closes_registered_legacy_connections_once_without_holding_locks() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        let _guard_release = register_admission_guard(AdmissionGuard::new(
            "https://account.example",
            || true,
        ));
        let first = Arc::new(AtomicUsize::new(0));
        let first_counter = first.clone();
        let registration = register_legacy_connection(move || {
            // Reentering the registry from the close callback must not deadlock.
            let _ = remote_connections_open();
            let _ = can_admit_remote_session();
            first_counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("first legacy connection");
        let second = Arc::new(AtomicUsize::new(0));
        let second_counter = second.clone();
        let second_registration = register_legacy_connection(move || {
            second_counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("second legacy connection");
        assert!(remote_connections_open());

        drop(registration);
        close_all_with("remote access disabled", HOST_SESSION_CLOSE_REVOKED);
        assert_eq!(first.load(Ordering::SeqCst), 0);
        assert_eq!(second.load(Ordering::SeqCst), 1);
        drop(second_registration);
        assert_eq!(second.load(Ordering::SeqCst), 1);
        close_all_with("remote access disabled", HOST_SESSION_CLOSE_REVOKED);
        assert_eq!(second.load(Ordering::SeqCst), 1);
        assert!(!remote_connections_open());
    }

    #[test]
    fn controller_attested_admission_bypasses_enforced_guard_and_release_is_idempotent() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        assert!(!can_admit_remote_session());
        let mut first = register_controller_attested_admission();
        assert!(can_admit_remote_session());
        let mut second = register_controller_attested_admission();
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        let registration = register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("controller-attested admission admits the connection");

        first.release();
        first.release();
        assert!(can_admit_remote_session());
        // closeAll still enforces legacy cleanup while enforcement is active.
        close_all_with("remote access disabled", HOST_SESSION_CLOSE_REVOKED);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(can_admit_remote_session());
        drop(registration);
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        second.release();
        assert!(!can_admit_remote_session());
        assert!(!remote_connections_open());
    }

    #[test]
    fn require_remote_session_admission_skips_prepare_only_for_local_issuance() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        let prepares = Arc::new(AtomicUsize::new(0));
        let prepare_counter = prepares.clone();
        let available = Arc::new(AtomicBool::new(false));
        let flag = available.clone();
        let _guard_release = register_admission_guard(
            AdmissionGuard::new("https://account.example", move || {
                flag.load(Ordering::SeqCst)
            })
            .with_prepare(move || {
                prepare_counter.fetch_add(1, Ordering::SeqCst);
            }),
        );

        assert_eq!(require_remote_session_admission(Some("local")), Ok(()));
        assert_eq!(prepares.load(Ordering::SeqCst), 0);
        assert_eq!(
            require_remote_session_admission(Some("remote")),
            Err(RemoteSessionAdmissionRefused)
        );
        assert_eq!(prepares.load(Ordering::SeqCst), 1);
        assert_eq!(
            require_remote_session_admission(None),
            Err(RemoteSessionAdmissionRefused)
        );
        assert_eq!(prepares.load(Ordering::SeqCst), 2);

        available.store(true, Ordering::SeqCst);
        assert_eq!(require_remote_session_admission(Some("remote")), Ok(()));
        assert_eq!(prepares.load(Ordering::SeqCst), 3);
        assert_eq!(
            REMOTE_AUTHORIZATION_UNAVAILABLE_MESSAGE,
            "Remote authorization unavailable."
        );
    }

    #[test]
    fn admit_legacy_connection_prepares_freshness_before_refusing_or_registering() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let _guard = test_lock();
        let _state = RemoteAdmissionResetGuard::new();
        set_remote_billing_enforced(true);
        let prepares = Arc::new(AtomicUsize::new(0));
        let prepare_counter = prepares.clone();
        let available = Arc::new(AtomicBool::new(false));
        let flag = available.clone();
        let _guard_release = register_admission_guard(
            AdmissionGuard::new("https://account.example", move || {
                flag.load(Ordering::SeqCst)
            })
            .with_prepare(move || {
                prepare_counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let listeners = Arc::new(AtomicUsize::new(0));
        let listener_counter = listeners.clone();
        let subscription = on_connection_opened(move || {
            listener_counter.fetch_add(1, Ordering::SeqCst);
        });

        assert!(admit_legacy_connection(|| {}).is_none());
        assert_eq!(prepares.load(Ordering::SeqCst), 1);
        assert_eq!(listeners.load(Ordering::SeqCst), 0);

        available.store(true, Ordering::SeqCst);
        let registration = admit_legacy_connection(|| {});
        assert!(registration.is_some());
        assert_eq!(prepares.load(Ordering::SeqCst), 2);
        assert_eq!(listeners.load(Ordering::SeqCst), 1);
        assert!(remote_connections_open());
        drop(registration);
        assert!(!remote_connections_open());
        drop(subscription);
    }
}
