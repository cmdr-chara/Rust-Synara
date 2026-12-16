//! Host-side remote authorization polling, port of the host half of upstream
//! server hostConnectivity + cloudflare/authorization.ts.
//!
//! Upstream's host connectivity keeps a live authorization lease: it polls the
//! account service with a HostProof snapshot, revalidates live remote sessions
//! (`reverify`), retires revoked devices durably, and stops admission when the
//! account no longer authorizes the host. This port keeps the smallest durable
//! piece of that machine. The local build has no paid-admission gate, so the
//! poll only revalidates the session registry and device trust; it never
//! invents admission for a new stream.
//!
//! Everything here is inert unless the account file describes a complete host
//! link and a host identity exists. A loopback-only install therefore never
//! contacts the account service and never touches remote sessions.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::remote_sessions::{
    self, AuthorizationSnapshot, HOST_SESSION_CLOSE_REVOKED, REMOTE_SESSION_RESTART_CLOSE_CODE,
};

/// Lease lifetime upstream grants one successful snapshot.
pub const REMOTE_AUTHORIZATION_LEASE_MS: u64 = 60_000;
/// Revocation cadence while the host expects connected work.
pub const REMOTE_REVOCATION_POLL_MS: u64 = 10_000;
/// Refusal backoff ceiling.
pub const REMOTE_REFUSED_POLL_MAX_MS: u64 = 60_000;
/// Ownership denials must repeat this many times...
pub const REMOTE_PERMANENT_DENIAL_CONFIRMATIONS: u32 = 3;
/// ...and keep recurring across this window before trust is retired.
pub const REMOTE_PERMANENT_DENIAL_MS: u64 = 5 * 60_000;

const OWNERSHIP_DENIAL_CODES: [&str; 3] = ["host_not_linked", "host_not_found", "not_host_owner"];
const ENROLLMENT_REFUSAL_MESSAGE: &str = "Remote test access is not enabled for this account";

/// The account service's authorization snapshot, including the durable
/// revocation fields the local session registry needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAuthorization {
    pub discoverable: bool,
    pub owner_user_id: String,
    pub owner_in_org: bool,
    pub revoked_device_jkts: Vec<String>,
    pub pending_revocation_device_jkts: Vec<String>,
}

impl HostAuthorization {
    /// The subset `remote_sessions::reverify` consumes.
    pub fn snapshot(&self) -> AuthorizationSnapshot {
        AuthorizationSnapshot {
            discoverable: self.discoverable,
            owner_user_id: self.owner_user_id.clone(),
            owner_in_org: self.owner_in_org,
            revoked_device_jkts: self.revoked_device_jkts.clone(),
        }
    }

    /// Parses the account service's `{discoverable, ownerUserId, ownerInOrg,
    /// revokedDeviceJkts, pendingRevocationDeviceJkts}` body. Missing
    /// revocation lists read as empty, matching upstream's optional pending
    /// field and its array default for revoked devices.
    pub fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            discoverable: value.get("discoverable")?.as_bool()?,
            owner_user_id: value.get("ownerUserId")?.as_str()?.to_string(),
            owner_in_org: value.get("ownerInOrg")?.as_bool()?,
            revoked_device_jkts: string_array(value.get("revokedDeviceJkts")),
            pending_revocation_device_jkts: string_array(value.get("pendingRevocationDeviceJkts")),
        })
    }
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A typed account answer. Transport failures use status 0, matching the
/// local account client's own convention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizationError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl AuthorizationError {
    /// The owner lacks remote access (no subscription, or not enrolled while
    /// access is test-only). Unlike an ownership denial this keeps device
    /// trust and can clear on its own.
    fn is_remote_access_refusal(&self) -> bool {
        self.status == 403
            && (self.code == "subscription_required"
                || (self.code == "not_host_owner" && self.message == ENROLLMENT_REFUSAL_MESSAGE))
    }

    /// The host no longer belongs to its owner: unlinked, deleted or handed
    /// over. These are the only answers that may retire trust, and only after
    /// the confirmation window.
    fn is_ownership_denial(&self) -> bool {
        matches!(self.status, 401 | 403 | 404)
            && OWNERSHIP_DENIAL_CODES.contains(&self.code.as_str())
    }
}

/// The fake seam used by tests and the live account client.
pub trait AccountAuthorizationClient: Send + Sync {
    fn fetch_authorization(&self, host_id: &str) -> Result<HostAuthorization, AuthorizationError>;

    /// Acknowledges delivered revocations so the account service can stop
    /// replaying them. Best-effort, exactly upstream.
    fn acknowledge_device_revocations(
        &self,
        _host_id: &str,
        _device_jkts: &[String],
    ) -> Result<(), AuthorizationError> {
        Ok(())
    }
}

/// Durable device trust operations. Closing live sockets is handled by the
/// session registry, so the fake only records durable changes.
pub trait AuthorizationTrust: Send + Sync {
    fn revoke_device(&self, device_jkt: &str);
    fn disable(&self);
}

#[derive(Debug, Clone)]
pub struct PollConfig {
    pub poll_interval_ms: u64,
    pub lease_ms: u64,
    pub refused_poll_max_ms: u64,
    pub permanent_denial_confirmations: u32,
    pub permanent_denial_ms: u64,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: REMOTE_REVOCATION_POLL_MS,
            lease_ms: REMOTE_AUTHORIZATION_LEASE_MS,
            refused_poll_max_ms: REMOTE_REFUSED_POLL_MAX_MS,
            permanent_denial_confirmations: REMOTE_PERMANENT_DENIAL_CONFIRMATIONS,
            permanent_denial_ms: REMOTE_PERMANENT_DENIAL_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Granted,
    Refused,
    OwnershipDenied,
    Failed,
}

#[derive(Debug, Clone, Copy)]
struct Denial {
    since_ms: u64,
    count: u32,
}

/// One poll's worth of state. `check_once` is the deterministic unit tests
/// drive; `spawn` is the live loop that supplies the wall clock.
pub struct AuthorizationPoller {
    host_id: String,
    client: Arc<dyn AccountAuthorizationClient>,
    trust: Arc<dyn AuthorizationTrust>,
    config: PollConfig,
    lease_until_ms: u64,
    expired: bool,
    permanently_denied: bool,
    refusals: u32,
    denial: Option<Denial>,
}

impl AuthorizationPoller {
    pub fn new(
        host_id: String,
        client: Arc<dyn AccountAuthorizationClient>,
        trust: Arc<dyn AuthorizationTrust>,
        config: PollConfig,
    ) -> Self {
        Self {
            host_id,
            client,
            trust,
            config,
            lease_until_ms: 0,
            expired: true,
            permanently_denied: false,
            refusals: 0,
            denial: None,
        }
    }

    #[allow(dead_code)]
    pub fn available(&self, now_ms: u64) -> bool {
        !self.permanently_denied && !self.expired && now_ms < self.lease_until_ms
    }

    pub fn permanently_denied(&self) -> bool {
        self.permanently_denied
    }

    /// Next cadence: permanent denial stops polling; consecutive refusals
    /// back off exponentially; every other answer restores the base cadence.
    pub fn next_delay_ms(&self) -> Option<u64> {
        if self.permanently_denied {
            return None;
        }
        if self.refusals > 0 {
            Some(exponential_backoff_ms(
                self.refusals,
                self.config.poll_interval_ms,
                self.config.refused_poll_max_ms,
            ))
        } else {
            Some(self.config.poll_interval_ms)
        }
    }

    /// Fetches one snapshot, applies it, and updates the lease/denial state.
    /// An ownership denial re-applies the snapshot first, exactly upstream:
    /// `ownerInOrg: false` must reach `reverify` before admission closes.
    pub fn check_once(&mut self, now_ms: u64) -> CheckOutcome {
        match self.client.fetch_authorization(&self.host_id) {
            Ok(authorization) => {
                self.apply(&authorization);
                // Any answer restores the normal cadence, including an
                // ownership loss reported in a snapshot body.
                self.refusals = 0;
                if !authorization.owner_in_org {
                    self.deny(now_ms);
                    return CheckOutcome::OwnershipDenied;
                }
                self.denial = None;
                self.lease_until_ms = now_ms.saturating_add(self.config.lease_ms);
                self.expired = false;
                CheckOutcome::Granted
            }
            Err(error) => {
                if error.is_remote_access_refusal() {
                    self.refusals = self.refusals.saturating_add(1);
                    self.denial = None;
                    self.close_unavailable(false);
                    CheckOutcome::Refused
                } else if error.is_ownership_denial() {
                    self.refusals = 0;
                    self.deny(now_ms);
                    CheckOutcome::OwnershipDenied
                } else {
                    // Stale proof, outage or proxy page: let the lease lapse.
                    self.refusals = 0;
                    CheckOutcome::Failed
                }
            }
        }
    }

    /// Closes connected work once an uninterrupted lease runs out. Repeated
    /// calls are harmless until a later success re-establishes the lease.
    pub fn expire_if_due(&mut self, now_ms: u64) {
        if self.expired || self.permanently_denied || now_ms < self.lease_until_ms {
            return;
        }
        self.expired = true;
        self.close_unavailable(false);
    }

    /// Retires revoked devices durably, acknowledges their delivery, then
    /// revalidates every live session against the snapshot.
    fn apply(&self, authorization: &HostAuthorization) {
        for jkt in &authorization.revoked_device_jkts {
            self.trust.revoke_device(jkt);
            remote_sessions::close_for_device(jkt);
        }
        if !authorization.pending_revocation_device_jkts.is_empty() {
            let _ = self.client.acknowledge_device_revocations(
                &self.host_id,
                &authorization.pending_revocation_device_jkts,
            );
        }
        remote_sessions::reverify(&authorization.snapshot());
    }

    /// An ownership denial closes admission at once but retires trust only
    /// after the denial repeats past the confirmation window.
    fn deny(&mut self, now_ms: u64) {
        let (count, since_ms) = match self.denial {
            Some(existing) => {
                let next = Denial {
                    since_ms: existing.since_ms,
                    count: existing.count.saturating_add(1),
                };
                self.denial = Some(next);
                (next.count, next.since_ms)
            }
            None => {
                let next = Denial {
                    since_ms: now_ms,
                    count: 1,
                };
                self.denial = Some(next);
                (next.count, next.since_ms)
            }
        };
        self.expired = true;
        self.lease_until_ms = 0;
        let confirmed = count >= self.config.permanent_denial_confirmations
            && now_ms.saturating_sub(since_ms) >= self.config.permanent_denial_ms;
        if !confirmed {
            self.close_unavailable(false);
            return;
        }
        self.permanently_denied = true;
        self.trust.disable();
        self.close_unavailable(true);
    }

    fn close_unavailable(&self, permanent: bool) {
        remote_sessions::close_all_with(
            "Remote authorization unavailable",
            if permanent {
                HOST_SESSION_CLOSE_REVOKED
            } else {
                REMOTE_SESSION_RESTART_CLOSE_CODE
            },
        );
    }
}

fn exponential_backoff_ms(failures: u32, base_ms: u64, max_ms: u64) -> u64 {
    let exponent = failures.saturating_sub(1).min(30);
    max_ms.min(base_ms.saturating_mul(1u64 << exponent))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn now_iso() -> String {
    chrono::DateTime::from_timestamp_millis(now_ms() as i64)
        .map(|value| value.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default()
}

// ── Live account client ─────────────────────────────────────────────────────

struct LiveAccountAuthorizationClient {
    account_url: String,
    api_issuer: String,
    environment_id: String,
    key_generation: u64,
    identity_path: std::path::PathBuf,
}

impl LiveAccountAuthorizationClient {
    fn host_proof(&self, host_id: &str) -> Result<String, AuthorizationError> {
        let identity = crate::host_identity::read_host_identity(&self.identity_path)
            .map_err(|message| AuthorizationError {
                status: 0,
                code: "host_identity_unavailable".to_string(),
                message,
            })?
            .ok_or_else(|| AuthorizationError {
                status: 0,
                code: "host_identity_unavailable".to_string(),
                message: "The host identity is missing".to_string(),
            })?;
        crate::host_identity::mint_host_proof(
            &identity,
            &self.api_issuer,
            &self.environment_id,
            host_id,
            self.key_generation,
        )
        .map_err(|message| AuthorizationError {
            status: 0,
            code: "host_proof_failed".to_string(),
            message,
        })
    }

    fn account_error(error: crate::account::AccountError) -> AuthorizationError {
        AuthorizationError {
            status: error.status(),
            code: error.code().to_string(),
            message: error.message().to_string(),
        }
    }
}

impl AccountAuthorizationClient for LiveAccountAuthorizationClient {
    fn fetch_authorization(&self, host_id: &str) -> Result<HostAuthorization, AuthorizationError> {
        let proof = self.host_proof(host_id)?;
        let value = crate::account::AccountClient::new(&self.account_url)
            .request_host_proof(
                reqwest::Method::GET,
                &format!("/api/v1/hosts/{host_id}/authorization"),
                &proof,
                None,
            )
            .map_err(Self::account_error)?;
        HostAuthorization::from_value(&value).ok_or_else(|| AuthorizationError {
            status: 0,
            code: "invalid_snapshot".to_string(),
            message: "The account service returned an incomplete authorization snapshot"
                .to_string(),
        })
    }

    fn acknowledge_device_revocations(
        &self,
        host_id: &str,
        device_jkts: &[String],
    ) -> Result<(), AuthorizationError> {
        let proof = self.host_proof(host_id)?;
        crate::account::AccountClient::new(&self.account_url)
            .request_host_proof(
                reqwest::Method::POST,
                &format!("/api/v1/hosts/{host_id}/device-revocations/ack"),
                &proof,
                Some(serde_json::json!({ "deviceJkts": device_jkts })),
            )
            .map(|_| ())
            .map_err(Self::account_error)
    }
}

// ── Live durable trust ──────────────────────────────────────────────────────

struct LiveAuthorizationTrust;

fn local_trust_scope() -> Option<(rusqlite::Connection, crate::remote_pairing::TrustScope)> {
    let state_dir = crate::todo::state_dir();
    let environment_id = crate::server_env::environment_id(&state_dir)?;
    let secrets_dir = format!("{state_dir}/secrets");
    let scope = crate::remote_pairing::local_scope(&secrets_dir, &environment_id)?;
    let conn = crate::remote_pairing::open().ok()?;
    Some((conn, scope))
}

impl AuthorizationTrust for LiveAuthorizationTrust {
    fn revoke_device(&self, device_jkt: &str) {
        if let Some((conn, scope)) = local_trust_scope() {
            let _ = crate::remote_pairing::revoke_device(&conn, &scope, device_jkt);
        }
        remote_sessions::close_for_device(device_jkt);
    }

    fn disable(&self) {
        if let Some((conn, scope)) = local_trust_scope() {
            let _ =
                crate::remote_pairing::reset_environment(&conn, &scope.environment_id, &now_iso());
        }
    }
}

// ── Wiring ──────────────────────────────────────────────────────────────────

struct LinkedHost {
    host_id: String,
    key_generation: u64,
    account_url: String,
    api_issuer: String,
    environment_id: String,
    identity_path: std::path::PathBuf,
}

/// A complete host link is the gate for all account polling. A legacy
/// mixed-owner file and a loopback-only install both return `None`, mirroring
/// upstream's early return before any remote work starts.
fn linked_host() -> Option<LinkedHost> {
    let stored = crate::account::read_session_file()?;
    let host_id = stored.get("hostId")?.as_str()?.to_string();
    let owner = stored.get("hostOwnerUserId")?.as_str()?.to_string();
    let key_generation = stored.get("hostKeyGeneration")?.as_u64()?;
    let account_url = stored.get("accountUrl")?.as_str()?.to_string();
    if stored
        .get("userId")
        .and_then(Value::as_str)
        .is_some_and(|user| user != owner)
    {
        return None;
    }
    let state_dir = crate::todo::state_dir();
    let environment_id = crate::server_env::environment_id(&state_dir)?;
    let secrets_dir = format!("{state_dir}/secrets");
    let identity_path = crate::host_identity::host_identity_path(&secrets_dir);
    crate::host_identity::read_host_identity(&identity_path).ok()??;
    Some(LinkedHost {
        host_id,
        key_generation,
        api_issuer: crate::account::account_api_issuer(&account_url),
        account_url,
        environment_id,
        identity_path,
    })
}

/// Starts the polling loop for the linked host, if any. Detached like the
/// existing expiration sweep; the process lifespan bounds it. A 250 ms wake
/// slice lets the 60 s lease expire promptly without a second timer thread.
pub fn spawn_if_linked() {
    let Some(link) = linked_host() else {
        return;
    };
    let client = Arc::new(LiveAccountAuthorizationClient {
        account_url: link.account_url,
        api_issuer: link.api_issuer,
        environment_id: link.environment_id,
        key_generation: link.key_generation,
        identity_path: link.identity_path,
    });
    let trust = Arc::new(LiveAuthorizationTrust);
    let host_id = link.host_id;
    std::thread::spawn(move || {
        let mut poller = AuthorizationPoller::new(host_id, client, trust, PollConfig::default());
        loop {
            poller.check_once(now_ms());
            let Some(delay) = poller.next_delay_ms() else {
                break;
            };
            let deadline = now_ms().saturating_add(delay);
            loop {
                let now = now_ms();
                poller.expire_if_due(now);
                if poller.permanently_denied() || now >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis((deadline - now).min(250)));
            }
            if poller.permanently_denied() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeClient {
        response: Mutex<Result<HostAuthorization, AuthorizationError>>,
        acknowledged: Mutex<Vec<Vec<String>>>,
    }

    impl FakeClient {
        fn new(response: Result<HostAuthorization, AuthorizationError>) -> Arc<Self> {
            Arc::new(Self {
                response: Mutex::new(response),
                acknowledged: Mutex::new(Vec::new()),
            })
        }

        fn set(&self, response: Result<HostAuthorization, AuthorizationError>) {
            *self.response.lock().unwrap() = response;
        }
    }

    impl AccountAuthorizationClient for FakeClient {
        fn fetch_authorization(
            &self,
            _host_id: &str,
        ) -> Result<HostAuthorization, AuthorizationError> {
            self.response.lock().unwrap().clone()
        }

        fn acknowledge_device_revocations(
            &self,
            _host_id: &str,
            device_jkts: &[String],
        ) -> Result<(), AuthorizationError> {
            self.acknowledged.lock().unwrap().push(device_jkts.to_vec());
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeTrust {
        revoked: Mutex<Vec<String>>,
        disabled: AtomicBool,
    }

    impl AuthorizationTrust for FakeTrust {
        fn revoke_device(&self, device_jkt: &str) {
            self.revoked.lock().unwrap().push(device_jkt.to_string());
        }

        fn disable(&self) {
            self.disabled.store(true, Ordering::SeqCst);
        }
    }

    fn authorization(
        discoverable: bool,
        owner_in_org: bool,
        revoked: Vec<&str>,
        pending: Vec<&str>,
    ) -> HostAuthorization {
        HostAuthorization {
            discoverable,
            owner_user_id: "owner".to_string(),
            owner_in_org,
            revoked_device_jkts: revoked.into_iter().map(str::to_string).collect(),
            pending_revocation_device_jkts: pending.into_iter().map(str::to_string).collect(),
        }
    }

    fn config() -> PollConfig {
        PollConfig {
            poll_interval_ms: 10,
            lease_ms: REMOTE_AUTHORIZATION_LEASE_MS,
            refused_poll_max_ms: 80,
            permanent_denial_confirmations: REMOTE_PERMANENT_DENIAL_CONFIRMATIONS,
            permanent_denial_ms: REMOTE_PERMANENT_DENIAL_MS,
        }
    }

    #[test]
    fn parses_snapshot_and_treats_missing_revocation_lists_as_empty() {
        let parsed = HostAuthorization::from_value(&serde_json::json!({
            "discoverable": true,
            "ownerUserId": "owner",
            "orgId": "workspace",
            "ownerInOrg": true,
            "revokedDeviceJkts": ["a", "b"],
        }))
        .unwrap();
        assert!(parsed.discoverable);
        assert_eq!(parsed.owner_user_id, "owner");
        assert!(parsed.owner_in_org);
        assert_eq!(parsed.revoked_device_jkts, vec!["a", "b"]);
        assert!(parsed.pending_revocation_device_jkts.is_empty());
        assert!(HostAuthorization::from_value(&serde_json::json!({"ownerInOrg": true})).is_none());
    }

    #[test]
    fn granted_snapshot_revalidates_sessions_and_sets_the_lease() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let trust = Arc::new(FakeTrust::default());
        let mut poller =
            AuthorizationPoller::new("host-1".to_string(), client, trust.clone(), config());
        let (owner_id, mut owner_rx) =
            remote_sessions::add("owner-device", "owner", "relay", u64::MAX);
        let (member_id, mut member_rx) =
            remote_sessions::add("member-device", "member", "relay", u64::MAX);

        assert!(!poller.available(1_000));
        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert!(poller.available(1_000));
        assert!(poller.available(1_000 + REMOTE_AUTHORIZATION_LEASE_MS - 1));
        assert!(!poller.available(1_000 + REMOTE_AUTHORIZATION_LEASE_MS));
        assert!(owner_rx.try_recv().is_err());
        assert!(member_rx.try_recv().is_err());

        remote_sessions::remove(&owner_id);
        remote_sessions::remove(&member_id);
    }

    #[test]
    fn discoverability_off_drops_non_owner_sessions_through_reverify() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Ok(authorization(false, true, vec![], vec![])));
        let trust = Arc::new(FakeTrust::default());
        let mut poller = AuthorizationPoller::new("host-1".to_string(), client, trust, config());
        let (owner_id, mut owner_rx) =
            remote_sessions::add("owner-device", "owner", "relay", u64::MAX);
        let (member_id, mut member_rx) =
            remote_sessions::add("member-device", "member", "relay", u64::MAX);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert_eq!(
            member_rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                HOST_SESSION_CLOSE_REVOKED,
                "host authorization changed"
            ))
        );
        assert!(owner_rx.try_recv().is_err());
        assert!(!remote_sessions::list().iter().any(|s| s["id"] == member_id));

        remote_sessions::remove(&owner_id);
    }

    #[test]
    fn revoked_device_is_retired_durably_and_acknowledged() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Ok(authorization(
            true,
            true,
            vec!["device-revoked"],
            vec!["device-revoked"],
        )));
        let trust = Arc::new(FakeTrust::default());
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            trust.clone(),
            config(),
        );
        let (id, mut rx) = remote_sessions::add("device-revoked", "owner", "relay", u64::MAX);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert_eq!(
            trust.revoked.lock().unwrap().clone(),
            vec!["device-revoked".to_string()]
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                HOST_SESSION_CLOSE_REVOKED,
                "device revoked on host"
            ))
        );
        assert_eq!(
            client.acknowledged.lock().unwrap().clone(),
            vec![vec!["device-revoked".to_string()]]
        );
        assert!(!remote_sessions::list().iter().any(|s| s["id"] == id));
        assert!(!trust.disabled.load(Ordering::SeqCst));
    }

    #[test]
    fn access_refusal_keeps_trust_and_backs_off() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Err(AuthorizationError {
            status: 403,
            code: "subscription_required".to_string(),
            message: "The host owner's remote subscription is required".to_string(),
        }));
        let trust = Arc::new(FakeTrust::default());
        let mut poller =
            AuthorizationPoller::new("host-1".to_string(), client, trust.clone(), config());
        let (_id, mut rx) = remote_sessions::add("owner-device", "owner", "relay", u64::MAX);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Refused);
        assert!(!poller.available(1_000));
        assert_eq!(
            rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                REMOTE_SESSION_RESTART_CLOSE_CODE,
                "Remote authorization unavailable"
            ))
        );
        assert!(!trust.disabled.load(Ordering::SeqCst));
        assert!(trust.revoked.lock().unwrap().is_empty());
        assert_eq!(poller.next_delay_ms(), Some(10));

        assert_eq!(poller.check_once(2_000), CheckOutcome::Refused);
        assert_eq!(poller.next_delay_ms(), Some(20));
        assert_eq!(poller.check_once(3_000), CheckOutcome::Refused);
        assert_eq!(poller.next_delay_ms(), Some(40));
        assert_eq!(poller.check_once(4_000), CheckOutcome::Refused);
        assert_eq!(poller.next_delay_ms(), Some(80));
    }

    #[test]
    fn enrollment_refusal_is_not_an_ownership_denial() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Err(AuthorizationError {
            status: 403,
            code: "not_host_owner".to_string(),
            message: ENROLLMENT_REFUSAL_MESSAGE.to_string(),
        }));
        let trust = Arc::new(FakeTrust::default());
        let mut poller =
            AuthorizationPoller::new("host-1".to_string(), client, trust.clone(), config());
        assert_eq!(poller.check_once(1_000), CheckOutcome::Refused);
        assert!(!poller.permanently_denied());
        assert!(!trust.disabled.load(Ordering::SeqCst));
    }

    #[test]
    fn ownership_denial_retires_trust_only_after_the_confirmation_window() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Err(AuthorizationError {
            status: 404,
            code: "host_not_found".to_string(),
            message: "Host not found".to_string(),
        }));
        let trust = Arc::new(FakeTrust::default());
        let mut poller =
            AuthorizationPoller::new("host-1".to_string(), client, trust.clone(), config());

        assert_eq!(poller.check_once(0), CheckOutcome::OwnershipDenied);
        assert!(!trust.disabled.load(Ordering::SeqCst));
        assert_eq!(poller.check_once(1_000), CheckOutcome::OwnershipDenied);
        assert!(!trust.disabled.load(Ordering::SeqCst));

        // Third confirmation inside the window is still not enough.
        assert_eq!(poller.check_once(2_000), CheckOutcome::OwnershipDenied);
        assert!(!trust.disabled.load(Ordering::SeqCst));
        assert!(!poller.permanently_denied());
        assert_eq!(poller.next_delay_ms(), Some(10));

        // A fourth denial past the window retires trust and stops polling.
        assert_eq!(
            poller.check_once(REMOTE_PERMANENT_DENIAL_MS),
            CheckOutcome::OwnershipDenied
        );
        assert!(trust.disabled.load(Ordering::SeqCst));
        assert!(poller.permanently_denied());
        assert_eq!(poller.next_delay_ms(), None);
        assert!(!poller.available(REMOTE_PERMANENT_DENIAL_MS));
    }

    #[test]
    fn transient_failure_lets_the_lease_lapse_without_touching_trust() {
        let _guard = crate::remote_sessions::test_lock();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let trust = Arc::new(FakeTrust::default());
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            trust.clone(),
            config(),
        );
        let (id, mut rx) = remote_sessions::add("owner-device", "owner", "relay", u64::MAX);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        client.set(Err(AuthorizationError {
            status: 500,
            code: "internal_error".to_string(),
            message: "Request failed".to_string(),
        }));
        assert_eq!(poller.check_once(2_000), CheckOutcome::Failed);
        assert!(poller.available(2_000));
        assert!(rx.try_recv().is_err());
        assert!(!trust.disabled.load(Ordering::SeqCst));

        poller.expire_if_due(1_000 + REMOTE_AUTHORIZATION_LEASE_MS);
        assert!(!poller.available(1_000 + REMOTE_AUTHORIZATION_LEASE_MS));
        assert_eq!(
            rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                REMOTE_SESSION_RESTART_CLOSE_CODE,
                "Remote authorization unavailable"
            ))
        );
        assert!(!trust.disabled.load(Ordering::SeqCst));
        assert!(!remote_sessions::list().iter().any(|s| s["id"] == id));

        // One expiry close only.
        poller.expire_if_due(1_000 + REMOTE_AUTHORIZATION_LEASE_MS + 10_000);
        assert!(rx.try_recv().is_err());
    }
}
