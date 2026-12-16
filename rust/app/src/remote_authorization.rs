//! Host-side remote authorization polling, port of the host half of upstream
//! server hostConnectivity + cloudflare/authorization.ts.
//!
//! Upstream's host connectivity keeps a live authorization lease: it polls the
//! account service with a HostProof snapshot, revalidates live remote sessions
//! (`reverify`), retires revoked devices durably, and stops admission when the
//! account no longer authorizes the host. Remote admission waits on a snapshot
//! as fresh as the revocation poll and, when the snapshot reports commercial
//! enforcement, requires a lease confirmed by a paid policy. This port keeps
//! the smallest durable piece of that machine; the live poller is also the
//! paid admission guard's freshness and availability source.
//!
//! Everything here is inert unless the account file describes a complete host
//! link and a host identity exists. A loopback-only install therefore never
//! contacts the account service, starts no live admission gate, and keeps its
//! existing local behavior.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
/// Cadence without open remote connections: admission fetches a fresh snapshot
/// instead of keeping the lease renewed.
pub const REMOTE_IDLE_POLL_MS: u64 = 5 * 60_000;
/// How long one snapshot request on the poll path may take. Every attempt is
/// bounded by this, and a timeout or transport failure is retried once at once.
pub const REMOTE_AUTHORIZATION_ATTEMPT_TIMEOUT_MS: u64 = 5_000;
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
    /// The account service's deployment policy flag. `None` is an older server
    /// that did not report commercial enforcement at all.
    pub remote_billing_enforced: Option<bool>,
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
            remote_billing_enforced: value.get("remoteBillingEnforced").and_then(Value::as_bool),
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

    fn is_subscription_required(&self) -> bool {
        self.status == 403 && self.code == "subscription_required"
    }

    /// The account service could not verify commercial policy while a paid
    /// lease had not yet been confirmed.
    fn is_billing_unavailable(&self) -> bool {
        self.status == 503 && self.code == "billing_unavailable"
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
    fn fetch_authorization(
        &self,
        host_id: &str,
        attempt_timeout: Duration,
    ) -> Result<HostAuthorization, AuthorizationError>;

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

/// Admission-visible lease state, published without the poller lock so paid
/// admission guards can read it from inside a policy notification.
#[derive(Default)]
struct AdmissionStatus {
    lease_until_ms: AtomicU64,
    monotonic_lease_until_ms: AtomicU64,
    expired: AtomicBool,
    permanently_denied: AtomicBool,
    stopped: AtomicBool,
    last_lease_was_paid: AtomicBool,
}

impl AdmissionStatus {
    fn new() -> Self {
        Self {
            expired: AtomicBool::new(true),
            ..Self::default()
        }
    }

    fn available(&self, now_ms: u64, monotonic_ms: u64) -> bool {
        !self.permanently_denied.load(Ordering::SeqCst)
            && !self.expired.load(Ordering::SeqCst)
            && !self.stopped.load(Ordering::SeqCst)
            && now_ms < self.lease_until_ms.load(Ordering::SeqCst)
            && monotonic_ms < self.monotonic_lease_until_ms.load(Ordering::SeqCst)
    }

    fn paid_available(&self, now_ms: u64, monotonic_ms: u64) -> bool {
        self.last_lease_was_paid.load(Ordering::SeqCst) && self.available(now_ms, monotonic_ms)
    }

    fn grant(&self, lease_until_ms: u64, monotonic_lease_until_ms: u64, paid: bool) {
        self.lease_until_ms.store(lease_until_ms, Ordering::SeqCst);
        self.monotonic_lease_until_ms
            .store(monotonic_lease_until_ms, Ordering::SeqCst);
        self.last_lease_was_paid.store(paid, Ordering::SeqCst);
        self.expired.store(false, Ordering::SeqCst);
    }

    fn clear_lease(&self) {
        self.lease_until_ms.store(0, Ordering::SeqCst);
        self.monotonic_lease_until_ms.store(0, Ordering::SeqCst);
        self.expired.store(true, Ordering::SeqCst);
    }

    fn mark_expired(&self) {
        self.expired.store(true, Ordering::SeqCst);
    }

    fn mark_permanently_denied(&self) {
        self.permanently_denied.store(true, Ordering::SeqCst);
    }

    fn mark_stopped(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub struct PollConfig {
    pub poll_interval_ms: u64,
    pub idle_poll_interval_ms: u64,
    pub lease_ms: u64,
    pub refused_poll_max_ms: u64,
    pub permanent_denial_confirmations: u32,
    pub permanent_denial_ms: u64,
    pub attempt_timeout_ms: u64,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: REMOTE_REVOCATION_POLL_MS,
            idle_poll_interval_ms: REMOTE_IDLE_POLL_MS,
            lease_ms: REMOTE_AUTHORIZATION_LEASE_MS,
            refused_poll_max_ms: REMOTE_REFUSED_POLL_MAX_MS,
            permanent_denial_confirmations: REMOTE_PERMANENT_DENIAL_CONFIRMATIONS,
            permanent_denial_ms: REMOTE_PERMANENT_DENIAL_MS,
            attempt_timeout_ms: REMOTE_AUTHORIZATION_ATTEMPT_TIMEOUT_MS,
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

#[derive(Default)]
struct WakeState {
    generation: u64,
    check_requested: bool,
    stopped: bool,
}

/// Abortable sleep seam shared by the live loop and external nudges. Upstream
/// uses AbortController + timers; here a Condvar lets `wake` re-read the cadence
/// and `checkSoon` request an immediate check without polling.
struct WakeSignal {
    state: Mutex<WakeState>,
    changed: Condvar,
}

impl WakeSignal {
    fn new() -> Self {
        Self {
            state: Mutex::new(WakeState::default()),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WakeState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn update(&self, change: impl FnOnce(&mut WakeState)) {
        let mut state = self.lock();
        change(&mut state);
        state.generation = state.generation.wrapping_add(1);
        self.changed.notify_all();
    }

    fn generation(&self) -> u64 {
        self.lock().generation
    }

    fn check_requested(&self) -> bool {
        self.lock().check_requested
    }

    fn take_check_requested(&self) -> bool {
        std::mem::replace(&mut self.lock().check_requested, false)
    }

    fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    fn wait_for_change(&self, generation: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if state.generation != generation || state.stopped {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|error| error.into_inner());
            state = guard;
        }
    }
}

fn process_monotonic_now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Shared handle used by the live event wiring to nudge the poller without
/// exposing its mutable poll state.
#[derive(Clone)]
pub struct AuthorizationWakeHandle {
    wake_signal: Arc<WakeSignal>,
}

impl AuthorizationWakeHandle {
    pub fn wake(&self) {
        self.wake_signal.update(|_| {});
    }

    pub fn check_soon(&self) {
        self.wake_signal
            .update(|state| state.check_requested = true);
    }

    fn generation(&self) -> u64 {
        self.wake_signal.generation()
    }

    fn wait_for_change(&self, generation: u64, timeout: Duration) {
        self.wake_signal.wait_for_change(generation, timeout);
    }
}

/// One poll's worth of state. `check_once` is the deterministic unit tests
/// drive; `spawn` is the live loop that supplies the wall clock.
pub struct AuthorizationPoller {
    host_id: String,
    client: Arc<dyn AccountAuthorizationClient>,
    trust: Arc<dyn AuthorizationTrust>,
    config: PollConfig,
    status: Arc<AdmissionStatus>,
    monotonic_now: Arc<dyn Fn() -> u64 + Send + Sync>,
    active: Arc<dyn Fn() -> bool + Send + Sync>,
    wake_signal: Arc<WakeSignal>,
    last_check_started_mono_ms: Option<u64>,
    last_check_settled_mono_ms: Option<u64>,
    billing_policy: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    billing_policy_at: Option<Arc<dyn Fn(bool, u64) + Send + Sync>>,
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
        let mut config = config;
        config.poll_interval_ms = config.poll_interval_ms.max(1);
        config.refused_poll_max_ms = config.refused_poll_max_ms.max(config.poll_interval_ms);
        config.idle_poll_interval_ms = config.idle_poll_interval_ms.max(config.poll_interval_ms);
        Self {
            host_id,
            client,
            trust,
            config,
            status: Arc::new(AdmissionStatus::new()),
            monotonic_now: Arc::new(process_monotonic_now_ms),
            active: Arc::new(|| true),
            wake_signal: Arc::new(WakeSignal::new()),
            last_check_started_mono_ms: None,
            last_check_settled_mono_ms: None,
            billing_policy: None,
            billing_policy_at: None,
            refusals: 0,
            denial: None,
        }
    }

    /// Overrides the "remote connections are open" predicate. Upstream defaults
    /// omitted `active` to always true and lets host connectivity supply
    /// `remoteSessions.remoteConnectionsOpen`.
    pub fn with_active(mut self, active: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        self.active = active;
        self
    }

    /// Overrides the monotonic clock used to bound the lease against wall-clock
    /// rollback and to enforce admission freshness. Primarily a test seam.
    #[allow(dead_code)]
    pub fn with_monotonic_now(
        mut self,
        monotonic_now: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        self.monotonic_now = monotonic_now;
        self
    }

    /// Notifies the host connectivity layer when an authenticated snapshot or
    /// refusal establishes the deployment billing policy, matching upstream's
    /// `rememberBillingPolicy`.
    #[allow(dead_code)]
    pub fn with_billing_policy(
        mut self,
        listener: impl Fn(bool) + Send + Sync + 'static,
    ) -> Self {
        self.billing_policy = Some(Arc::new(listener));
        self
    }

    /// Like `with_billing_policy`, but also supplies the monotonic start of the
    /// snapshot request that carried the flag, matching upstream's
    /// `rememberBillingPolicy(enforced, requestedAt)`.
    pub fn with_billing_policy_at(
        mut self,
        listener: impl Fn(bool, u64) + Send + Sync + 'static,
    ) -> Self {
        self.billing_policy_at = Some(Arc::new(listener));
        self
    }

    /// A wall-clock jump cannot extend an authenticated lease: both the wall
    /// deadline and the monotonic deadline must still be ahead.
    #[allow(dead_code)]
    pub fn available(&self, now_ms: u64) -> bool {
        self.status.available(now_ms, (self.monotonic_now)())
    }

    /// Admission among paid hosts requires the current lease to have been
    /// confirmed by a snapshot that reported commercial enforcement.
    #[allow(dead_code)]
    pub fn paid_available(&self, now_ms: u64) -> bool {
        self.status
            .paid_available(now_ms, (self.monotonic_now)())
    }

    pub fn permanently_denied(&self) -> bool {
        self.status.permanently_denied.load(Ordering::SeqCst)
    }

    /// Next cadence: permanent denial stops polling; `checkSoon` asks for an
    /// immediate check; an idle host uses its slower cadence; otherwise
    /// consecutive refusals back off exponentially.
    pub fn next_delay_ms(&self) -> Option<u64> {
        if self.permanently_denied() {
            return None;
        }
        if self.wake_signal.check_requested() {
            return Some(0);
        }
        if !(self.active)() {
            return Some(self.config.idle_poll_interval_ms);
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

    /// How long the loop should sleep before the next check, measured from the
    /// previous check's settle time so waking onto a faster cadence checks at
    /// once instead of waiting a fresh interval.
    pub fn wait_ms(&self) -> Option<u64> {
        let delay = self.next_delay_ms()?;
        if delay == 0 {
            return Some(0);
        }
        let Some(settled) = self.last_check_settled_mono_ms else {
            return Some(0);
        };
        let due = settled.saturating_add(delay);
        Some(due.saturating_sub((self.monotonic_now)()))
    }

    /// Re-reads the cadence now, for example when a remote connection opens.
    #[allow(dead_code)]
    pub fn wake(&self) {
        self.wake_signal.update(|_| {});
    }

    /// Checks as soon as any check in flight settles.
    #[allow(dead_code)]
    pub fn check_soon(&self) {
        self.wake_signal
            .update(|state| state.check_requested = true);
    }

    /// The cloneable handle external events hold; it shares this poller's
    /// wake signal without exposing poll state.
    pub fn wake_handle(&self) -> AuthorizationWakeHandle {
        AuthorizationWakeHandle {
            wake_signal: self.wake_signal.clone(),
        }
    }

    #[allow(dead_code)]
    pub fn stop(&self) {
        self.status.mark_stopped();
        self.wake_signal.update(|state| state.stopped = true);
    }

    fn is_stopped(&self) -> bool {
        self.wake_signal.is_stopped()
    }

    /// Admission waits here first. Within one poll interval of the last check
    /// it decides on that answer, so on-demand checks never outpace the poll.
    pub fn ensure_fresh(&mut self, now_ms: u64) {
        if self.is_stopped() || self.permanently_denied() {
            return;
        }
        let fresh = self.last_check_started_mono_ms.is_some_and(|started| {
            (self.monotonic_now)()
                .saturating_sub(started)
                < self.config.poll_interval_ms
        });
        if !fresh {
            let _ = self.check_once(now_ms);
        }
    }

    /// Fetches one snapshot (with the per-attempt timeout and single retry),
    /// applies it, and updates the lease/denial state. An ownership denial
    /// re-applies the snapshot first, exactly upstream: `ownerInOrg: false`
    /// must reach `reverify` before admission closes.
    pub fn check_once(&mut self, now_ms: u64) -> CheckOutcome {
        self.wake_signal.take_check_requested();
        self.last_check_started_mono_ms = Some((self.monotonic_now)());
        let outcome = self.run_check(now_ms);
        let settled = (self.monotonic_now)();
        self.last_check_settled_mono_ms = Some(settled);
        outcome
    }

    fn note_billing_policy(&self, enforced: bool) {
        if let Some(listener) = &self.billing_policy {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(enforced);
            }));
        }
    }

    fn note_billing_policy_at(&self, enforced: bool, requested_at: u64) {
        if let Some(listener) = &self.billing_policy_at {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(enforced, requested_at);
            }));
        }
    }

    fn run_check(&mut self, now_ms: u64) -> CheckOutcome {
        if self.is_stopped() {
            return CheckOutcome::Failed;
        }
        let host_id = self.host_id.clone();
        let client = self.client.clone();
        let attempt_timeout = Duration::from_millis(self.config.attempt_timeout_ms);
        let requested_at = Arc::new(AtomicU64::new(0));
        let requested_at_slot = requested_at.clone();
        let monotonic_now = self.monotonic_now.clone();
        let result = request_authorization_snapshot(
            attempt_timeout,
            || self.is_stopped(),
            |timeout| {
                requested_at_slot.store((monotonic_now)(), Ordering::SeqCst);
                client.fetch_authorization(&host_id, timeout)
            },
        );
        let requested_at = requested_at.load(Ordering::SeqCst);
        match result {
            Ok(authorization) => {
                if let Some(enforced) = authorization.remote_billing_enforced {
                    self.note_billing_policy(enforced);
                    self.note_billing_policy_at(enforced, requested_at);
                } else {
                    // The account service did not carry the policy flag: wait
                    // for the deployment policy, and refuse to treat an
                    // enforced deployment as unenforced.
                    remote_sessions::prepare_billing_policy();
                    if remote_sessions::remote_billing_enforced() {
                        self.refusals = 0;
                        return CheckOutcome::Failed;
                    }
                }
                self.apply(&authorization);
                // Any answer restores the normal cadence, including an
                // ownership loss reported in a snapshot body.
                self.refusals = 0;
                if !authorization.owner_in_org {
                    self.deny(now_ms);
                    return CheckOutcome::OwnershipDenied;
                }
                self.denial = None;
                let monotonic = (self.monotonic_now)();
                self.status.grant(
                    now_ms.saturating_add(self.config.lease_ms),
                    monotonic.saturating_add(self.config.lease_ms),
                    authorization.remote_billing_enforced == Some(true),
                );
                CheckOutcome::Granted
            }
            Err(error) => {
                if error.is_subscription_required() || error.is_billing_unavailable() {
                    self.note_billing_policy(true);
                    self.note_billing_policy_at(true, requested_at);
                }
                let unverified_paid_cutover =
                    error.is_billing_unavailable() && !self.last_lease_was_paid();
                if error.is_remote_access_refusal() || unverified_paid_cutover {
                    if unverified_paid_cutover {
                        self.refusals = 0;
                    } else {
                        self.refusals = self.refusals.saturating_add(1);
                    }
                    self.denial = None;
                    self.clear_lease();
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

    fn last_lease_was_paid(&self) -> bool {
        self.status.last_lease_was_paid.load(Ordering::SeqCst)
    }

    /// Closes connected work once an uninterrupted lease runs out. Repeated
    /// calls are harmless until a later success re-establishes the lease.
    pub fn expire_if_due(&mut self, now_ms: u64) {
        if self.status.expired.load(Ordering::SeqCst)
            || self.permanently_denied()
            || self.is_stopped()
        {
            return;
        }
        if self.available(now_ms) {
            return;
        }
        self.status.mark_expired();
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
        self.clear_lease();
        let confirmed = count >= self.config.permanent_denial_confirmations
            && now_ms.saturating_sub(since_ms) >= self.config.permanent_denial_ms;
        if !confirmed {
            self.close_unavailable(false);
            return;
        }
        self.status.mark_permanently_denied();
        self.trust.disable();
        self.close_unavailable(true);
    }

    fn clear_lease(&mut self) {
        self.status.clear_lease();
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

/// Shared handle used by live remote admission paths. Availability reads the
/// published lease state without taking the poller lock; only freshness
/// preparation serializes with the polling loop.
#[derive(Clone)]
pub struct AuthorizationAdmissionHandle {
    poller: Arc<Mutex<AuthorizationPoller>>,
    status: Arc<AdmissionStatus>,
    monotonic_now: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl AuthorizationAdmissionHandle {
    fn new(poller: Arc<Mutex<AuthorizationPoller>>) -> Self {
        let (status, monotonic_now) = {
            let guard = poller.lock().unwrap_or_else(|error| error.into_inner());
            (guard.status.clone(), guard.monotonic_now.clone())
        };
        Self {
            poller,
            status,
            monotonic_now,
        }
    }

    pub fn ensure_fresh(&self) {
        let mut poller = self.poller.lock().unwrap_or_else(|error| error.into_inner());
        poller.ensure_fresh(now_ms());
    }

    pub fn available(&self) -> bool {
        self.status.available(now_ms(), (self.monotonic_now)())
    }

    pub fn paid_available(&self) -> bool {
        self.status
            .paid_available(now_ms(), (self.monotonic_now)())
    }

    /// The host connectivity admission predicate: a live lease, plus a paid
    /// lease through the admission guard whenever commercial enforcement is on.
    pub fn admits_remote(&self) -> bool {
        self.available()
            && (!remote_sessions::remote_billing_enforced()
                || remote_sessions::can_admit_remote_session())
    }
}

fn live_admission_slot() -> &'static Mutex<Option<AuthorizationAdmissionHandle>> {
    static SLOT: OnceLock<Mutex<Option<AuthorizationAdmissionHandle>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

fn live_admission() -> Option<AuthorizationAdmissionHandle> {
    live_admission_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn install_live_admission(handle: AuthorizationAdmissionHandle) {
    *live_admission_slot()
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(handle);
}

/// Prepares and answers remote admission synchronously. The guard's freshness
/// fetch shares the poller lock with the poll thread, so concurrent admissions
/// decide on one fresh answer. A loopback-only install has no live poller and
/// keeps its existing local behavior.
pub fn admit_remote_now() -> bool {
    let Some(handle) = live_admission() else {
        return true;
    };
    handle.ensure_fresh();
    handle.admits_remote()
}

/// Async wrapper for the remote tunnel and resource ingress paths. The
/// freshness read can block on the account service, so it runs off the async
/// runtime thread; a worker failure refuses admission.
pub async fn admit_remote() -> bool {
    if live_admission().is_none() {
        return true;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::spawn_blocking(admit_remote_now)
            .await
            .unwrap_or(false),
        Err(_) => admit_remote_now(),
    }
}

/// Account answers that mean the snapshot request went unanswered: a dropped
/// or reset connection (status 0) or the attempt's own timeout (408). Any other
/// typed answer — refusals, ownership denials, 5xx — is returned unretried so
/// denial confirmation and refusal backoff count exactly one answer.
fn authorization_error_is_unanswered(error: &AuthorizationError) -> bool {
    error.code == "internal_error" && matches!(error.status, 0 | 408)
}

/// One snapshot request bounded per attempt, retried once at once when the
/// attempt timed out or failed in transport. Mirrors upstream's
/// `requestAuthorizationSnapshot`.
fn request_authorization_snapshot<T>(
    attempt_timeout: Duration,
    should_stop: impl Fn() -> bool,
    mut attempt: impl FnMut(Duration) -> Result<T, AuthorizationError>,
) -> Result<T, AuthorizationError> {
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match attempt(attempt_timeout) {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempts >= 2 || should_stop() || !authorization_error_is_unanswered(&error) {
                    return Err(error);
                }
            }
        }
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
    fn fetch_authorization(
        &self,
        host_id: &str,
        attempt_timeout: Duration,
    ) -> Result<HostAuthorization, AuthorizationError> {
        let proof = self.host_proof(host_id)?;
        let value = crate::account::AccountClient::new(&self.account_url)
            .request_host_proof_with_timeout(
                reqwest::Method::GET,
                &format!("/api/v1/hosts/{host_id}/authorization"),
                &proof,
                None,
                attempt_timeout,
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
    owner_user_id: String,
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
        owner_user_id: owner,
        key_generation,
        api_issuer: crate::account::account_api_issuer(&account_url),
        account_url,
        environment_id,
        identity_path,
    })
}

/// The live poller's `checkSoon` callback, registered under one process-global
/// slot like upstream's hostConnectivitySignals. Filling the slot replaces the
/// previous callback; dropping the guard clears only its own registration.
type AuthorizationNudge = Arc<dyn Fn() + Send + Sync>;

fn authorization_nudge_slot() -> &'static Mutex<Option<AuthorizationNudge>> {
    static SLOT: OnceLock<Mutex<Option<AuthorizationNudge>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub struct HostAuthorizationNudgeGuard {
    nudge: AuthorizationNudge,
}

impl Drop for HostAuthorizationNudgeGuard {
    fn drop(&mut self) {
        let mut slot = authorization_nudge_slot()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.nudge))
        {
            *slot = None;
        }
    }
}

pub fn register_host_authorization_nudge(
    nudge: impl Fn() + Send + Sync + 'static,
) -> HostAuthorizationNudgeGuard {
    let nudge: AuthorizationNudge = Arc::new(nudge);
    *authorization_nudge_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(nudge.clone());
    HostAuthorizationNudgeGuard { nudge }
}

/// This app revoked a device: check host authorization now, so the host applies
/// the tombstone and confirms delivery without waiting for an idle poll.
pub fn nudge_host_authorization() {
    let nudge = authorization_nudge_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(nudge) = nudge {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| nudge()));
    }
}

struct PollerEventWiring {
    _opened: crate::remote_sessions::ConnectionOpenedSubscription,
    _nudge: HostAuthorizationNudgeGuard,
}

/// Wires the two upstream events that share the poll's wake signal: a remote
/// connection opening re-reads the cadence (`wake`), and a local device
/// revocation asks for an immediate check (`checkSoon`).
fn wire_poller_events(poller: &AuthorizationPoller) -> PollerEventWiring {
    let wake = poller.wake_handle();
    let opened = {
        let wake = wake.clone();
        crate::remote_sessions::on_connection_opened(move || wake.wake())
    };
    let nudge = register_host_authorization_nudge(move || wake.check_soon());
    PollerEventWiring {
        _opened: opened,
        _nudge: nudge,
    }
}

fn lock_poller(
    poller: &Mutex<AuthorizationPoller>,
) -> std::sync::MutexGuard<'_, AuthorizationPoller> {
    poller.lock().unwrap_or_else(|error| error.into_inner())
}

/// Starts the polling loop for the linked host, if any. Detached like the
/// existing expiration sweep; the process lifespan bounds it. A 250 ms wake
/// slice lets the 60 s lease expire promptly without a second timer thread.
pub fn spawn_if_linked() {
    let Some(link) = linked_host() else {
        return;
    };
    // One poller per process: a second call while this one is live must not
    // start a competing loop or replace its event registrations.
    static POLLER_STARTED: OnceLock<()> = OnceLock::new();
    if POLLER_STARTED.set(()).is_err() {
        return;
    }
    static ADMISSION_GUARD: OnceLock<crate::remote_sessions::AdmissionGuardRelease> =
        OnceLock::new();
    let api_issuer = link.api_issuer.clone();
    let account_url = link.account_url.clone();
    let client = Arc::new(LiveAccountAuthorizationClient {
        account_url: link.account_url,
        api_issuer: link.api_issuer,
        environment_id: link.environment_id,
        key_generation: link.key_generation,
        identity_path: link.identity_path,
    });
    let trust = Arc::new(LiveAuthorizationTrust);
    let host_id = link.host_id;
    let owner_user_id = link.owner_user_id;
    let active: Arc<dyn Fn() -> bool + Send + Sync> =
        Arc::new(crate::remote_sessions::remote_connections_open);
    let poller =
        AuthorizationPoller::new(host_id.clone(), client, trust, PollConfig::default())
            .with_active(active)
            .with_billing_policy_at({
                let expected = crate::account::RemoteBillingPolicyExpectation {
                    account_url: account_url.clone(),
                    host_id: host_id.clone(),
                    owner_user_id: owner_user_id.clone(),
                };
                move |enforced, requested_at| {
                    let saved =
                        crate::account::record_remote_billing_policy(&expected, enforced);
                    if !saved {
                        // The linked host changed during remote authorization.
                        return;
                    }
                    if enforced {
                        crate::remote_sessions::set_remote_billing_enforced(true);
                        if !crate::remote_sessions::can_admit_remote_session() {
                            crate::remote_sessions::close_all_with(
                                "Remote billing policy requires authorization",
                                REMOTE_SESSION_RESTART_CLOSE_CODE,
                            );
                        }
                    }
                    let _ = crate::remote_billing_policy::record_remote_billing_policy_hint(
                        &crate::account::account_state_dir(),
                        &expected.account_url,
                        enforced,
                        None,
                        Some(requested_at),
                    );
                    if !enforced {
                        crate::remote_sessions::set_remote_billing_enforced(false);
                    }
                }
            });
    let wake = poller.wake_handle();
    let wiring = wire_poller_events(&poller);
    let poller = Arc::new(Mutex::new(poller));
    let admission = AuthorizationAdmissionHandle::new(poller.clone());
    install_live_admission(admission.clone());
    let guard = crate::remote_sessions::register_admission_guard(
        crate::remote_sessions::AdmissionGuard::new(api_issuer, {
            let admission = admission.clone();
            move || admission.paid_available()
        })
        .with_prepare({
            let admission = admission.clone();
            move || admission.ensure_fresh()
        }),
    );
    let _ = ADMISSION_GUARD.set(guard);
    std::thread::spawn(move || {
        let _wiring = wiring;
        'poll: loop {
            if lock_poller(&poller).is_stopped() {
                break;
            }
            {
                let mut guard = lock_poller(&poller);
                let _ = guard.check_once(now_ms());
            }
            {
                let guard = lock_poller(&poller);
                if guard.permanently_denied() || guard.is_stopped() {
                    break;
                }
            }
            loop {
                let Some(wait) = lock_poller(&poller).wait_ms() else {
                    break 'poll;
                };
                if lock_poller(&poller).is_stopped() {
                    break 'poll;
                }
                if wait == 0 {
                    break;
                }
                {
                    let mut guard = lock_poller(&poller);
                    guard.expire_if_due(now_ms());
                }
                {
                    let guard = lock_poller(&poller);
                    if guard.permanently_denied() || guard.is_stopped() {
                        break 'poll;
                    }
                }
                let generation = wake.generation();
                wake.wait_for_change(generation, Duration::from_millis(wait.min(250)));
                if wake.generation() != generation {
                    // `wake`/`checkSoon`: re-read the cadence instead of forcing a check.
                    continue;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    struct FakeClient {
        response: Mutex<Result<HostAuthorization, AuthorizationError>>,
        acknowledged: Mutex<Vec<Vec<String>>>,
        fetches: AtomicU64,
    }

    impl FakeClient {
        fn new(response: Result<HostAuthorization, AuthorizationError>) -> Arc<Self> {
            Arc::new(Self {
                response: Mutex::new(response),
                acknowledged: Mutex::new(Vec::new()),
                fetches: AtomicU64::new(0),
            })
        }

        fn set(&self, response: Result<HostAuthorization, AuthorizationError>) {
            *self.response.lock().unwrap() = response;
        }

        fn fetches(&self) -> u64 {
            self.fetches.load(Ordering::SeqCst)
        }
    }

    impl AccountAuthorizationClient for FakeClient {
        fn fetch_authorization(
            &self,
            _host_id: &str,
            _attempt_timeout: Duration,
        ) -> Result<HostAuthorization, AuthorizationError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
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
            remote_billing_enforced: None,
        }
    }

    fn authorization_with_billing(enforced: Option<bool>) -> HostAuthorization {
        let mut snapshot = authorization(true, true, vec![], vec![]);
        snapshot.remote_billing_enforced = enforced;
        snapshot
    }

    fn config() -> PollConfig {
        PollConfig {
            poll_interval_ms: 10,
            idle_poll_interval_ms: 500,
            lease_ms: REMOTE_AUTHORIZATION_LEASE_MS,
            refused_poll_max_ms: 80,
            permanent_denial_confirmations: REMOTE_PERMANENT_DENIAL_CONFIRMATIONS,
            permanent_denial_ms: REMOTE_PERMANENT_DENIAL_MS,
            attempt_timeout_ms: 50,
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
            "remoteBillingEnforced": true,
        }))
        .unwrap();
        assert!(parsed.discoverable);
        assert_eq!(parsed.owner_user_id, "owner");
        assert!(parsed.owner_in_org);
        assert_eq!(parsed.revoked_device_jkts, vec!["a", "b"]);
        assert!(parsed.pending_revocation_device_jkts.is_empty());
        assert_eq!(parsed.remote_billing_enforced, Some(true));
        let older = HostAuthorization::from_value(&serde_json::json!({
            "discoverable": true,
            "ownerUserId": "owner",
            "ownerInOrg": true,
        }))
        .unwrap();
        assert_eq!(older.remote_billing_enforced, None);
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

    fn timeout_error() -> AuthorizationError {
        AuthorizationError {
            status: 408,
            code: "internal_error".to_string(),
            message: "Request timed out".to_string(),
        }
    }

    fn dropped_connection_error() -> AuthorizationError {
        AuthorizationError {
            status: 0,
            code: "internal_error".to_string(),
            message: "Request failed".to_string(),
        }
    }

    struct FlakyClient {
        responses: Mutex<Vec<Result<HostAuthorization, AuthorizationError>>>,
        timeouts: Mutex<Vec<Duration>>,
    }

    impl AccountAuthorizationClient for FlakyClient {
        fn fetch_authorization(
            &self,
            _host_id: &str,
            attempt_timeout: Duration,
        ) -> Result<HostAuthorization, AuthorizationError> {
            self.timeouts.lock().unwrap().push(attempt_timeout);
            let mut responses = self.responses.lock().unwrap();
            if responses.len() > 1 {
                responses.remove(0)
            } else {
                responses[0].clone()
            }
        }
    }

    #[test]
    fn refusal_backoff_applies_while_active_and_idle_cadence_takes_over() {
        let _guard = crate::remote_sessions::test_lock();
        let active = Arc::new(AtomicBool::new(true));
        let flag = active.clone();
        let client = FakeClient::new(Err(AuthorizationError {
            status: 403,
            code: "subscription_required".to_string(),
            message: "The host owner's remote subscription is required".to_string(),
        }));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client,
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_active(Arc::new(move || flag.load(Ordering::SeqCst)));

        assert_eq!(poller.check_once(0), CheckOutcome::Refused);
        assert_eq!(poller.next_delay_ms(), Some(10));
        assert_eq!(poller.check_once(1), CheckOutcome::Refused);
        assert_eq!(poller.next_delay_ms(), Some(20));
        active.store(false, Ordering::SeqCst);
        assert_eq!(poller.next_delay_ms(), Some(500));
    }

    #[test]
    fn wake_rereads_cadence_and_check_soon_requests_an_immediate_check() {
        let _guard = crate::remote_sessions::test_lock();
        let active = Arc::new(AtomicBool::new(false));
        let active_flag = active.clone();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client,
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_active(Arc::new(move || active_flag.load(Ordering::SeqCst)))
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert_eq!(poller.wait_ms(), Some(500));

        // A connection opens long after the last check: wake re-reads the
        // active cadence and the check is already due (past poll interval).
        monotonic.store(100, Ordering::SeqCst);
        active.store(true, Ordering::SeqCst);
        poller.wake();
        assert_eq!(poller.wait_ms(), Some(0));

        assert_eq!(poller.check_once(1_010), CheckOutcome::Granted);
        assert_eq!(poller.wait_ms(), Some(10));

        poller.check_soon();
        assert_eq!(poller.next_delay_ms(), Some(0));
        assert_eq!(poller.wait_ms(), Some(0));
        assert_eq!(poller.check_once(1_020), CheckOutcome::Granted);
        assert_eq!(poller.next_delay_ms(), Some(10));
        assert_eq!(poller.wait_ms(), Some(10));
    }

    #[test]
    fn connection_opened_event_wakes_an_idle_poller_to_active_cadence() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client,
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_active(Arc::new(crate::remote_sessions::remote_connections_open))
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));
        let wiring = wire_poller_events(&poller);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert_eq!(poller.wait_ms(), Some(500));
        monotonic.store(100, Ordering::SeqCst);
        assert_eq!(poller.wait_ms(), Some(400));

        // A connection opens long after the last check: the real registry
        // listener wakes the poll, which re-reads the active cadence and finds
        // the check already due.
        let (id, _rx) =
            crate::remote_sessions::add("opened-device", "owner", "direct", u64::MAX);
        assert_eq!(poller.wait_ms(), Some(0));
        assert_eq!(poller.next_delay_ms(), Some(10));

        crate::remote_sessions::remove(&id);
        assert_eq!(poller.wait_ms(), Some(400));
        let legacy = crate::remote_sessions::register_legacy_connection(|| {})
            .expect("legacy connection admitted");
        assert_eq!(poller.wait_ms(), Some(0));
        drop(legacy);
        assert_eq!(poller.wait_ms(), Some(400));
        drop(wiring);
    }

    #[test]
    fn local_device_revocation_nudge_requests_check_soon_and_clears_on_drop() {
        let _guard = crate::remote_sessions::test_lock();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client,
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));
        let wiring = wire_poller_events(&poller);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert_eq!(poller.wait_ms(), Some(10));

        nudge_host_authorization();
        assert_eq!(poller.next_delay_ms(), Some(0));
        assert_eq!(poller.wait_ms(), Some(0));

        monotonic.store(1_010, Ordering::SeqCst);
        assert_eq!(poller.check_once(1_010), CheckOutcome::Granted);
        assert_eq!(poller.wait_ms(), Some(10));

        drop(wiring);
        nudge_host_authorization();
        assert_eq!(poller.next_delay_ms(), Some(10));
        assert_eq!(poller.wait_ms(), Some(10));
    }

    #[test]
    fn new_nudge_replaces_previous_and_dropping_stale_guard_keeps_current() {
        let _guard = crate::remote_sessions::test_lock();
        let first = Arc::new(AtomicU64::new(0));
        let second = Arc::new(AtomicU64::new(0));
        let first_guard = register_host_authorization_nudge({
            let first = first.clone();
            move || {
                first.fetch_add(1, Ordering::SeqCst);
            }
        });
        let second_guard = register_host_authorization_nudge({
            let second = second.clone();
            move || {
                second.fetch_add(1, Ordering::SeqCst);
            }
        });

        drop(first_guard);
        nudge_host_authorization();
        assert_eq!(first.load(Ordering::SeqCst), 0);
        assert_eq!(second.load(Ordering::SeqCst), 1);

        drop(second_guard);
        nudge_host_authorization();
        assert_eq!(second.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn monotonic_lease_resists_wall_clock_rollback() {
        let _guard = crate::remote_sessions::test_lock();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client,
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));
        let (id, mut rx) = remote_sessions::add("owner-device", "owner", "relay", u64::MAX);

        assert_eq!(poller.check_once(10_000), CheckOutcome::Granted);
        assert!(poller.available(10_000));

        monotonic.store(REMOTE_AUTHORIZATION_LEASE_MS - 1, Ordering::SeqCst);
        assert!(poller.available(1_000));
        monotonic.store(REMOTE_AUTHORIZATION_LEASE_MS, Ordering::SeqCst);
        assert!(!poller.available(1_000));

        poller.expire_if_due(1_000);
        assert_eq!(
            rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                REMOTE_SESSION_RESTART_CLOSE_CODE,
                "Remote authorization unavailable"
            ))
        );
        assert!(!remote_sessions::list().iter().any(|s| s["id"] == id));
    }

    #[test]
    fn poll_retries_a_timed_out_attempt_once_with_the_configured_timeout() {
        let _guard = crate::remote_sessions::test_lock();
        let client = Arc::new(FlakyClient {
            responses: Mutex::new(vec![
                Err(timeout_error()),
                Ok(authorization(true, true, vec![], vec![])),
            ]),
            timeouts: Mutex::new(Vec::new()),
        });
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            Arc::new(FakeTrust::default()),
            config(),
        );
        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert_eq!(
            client.timeouts.lock().unwrap().as_slice(),
            &[Duration::from_millis(50), Duration::from_millis(50)]
        );
    }

    #[test]
    fn snapshot_request_retries_once_on_timeout_or_dropped_connection() {
        let mut calls = 0;
        let mut timeouts = Vec::new();
        let result = request_authorization_snapshot(
            Duration::from_millis(50),
            || false,
            |timeout| {
                calls += 1;
                timeouts.push(timeout);
                if calls == 1 {
                    Err(timeout_error())
                } else {
                    Ok(authorization(true, true, vec![], vec![]))
                }
            },
        );
        assert!(result.is_ok());
        assert_eq!(calls, 2);
        assert_eq!(timeouts, vec![Duration::from_millis(50); 2]);

        calls = 0;
        let result = request_authorization_snapshot(
            Duration::from_millis(50),
            || false,
            |_| {
                calls += 1;
                if calls == 1 {
                    Err(dropped_connection_error())
                } else {
                    Ok(authorization(true, true, vec![], vec![]))
                }
            },
        );
        assert!(result.is_ok());
        assert_eq!(calls, 2);
    }

    #[test]
    fn snapshot_request_fails_after_two_stalled_attempts() {
        let mut calls = 0;
        let error = request_authorization_snapshot(
            Duration::from_millis(20),
            || false,
            |_| {
                calls += 1;
                Err::<HostAuthorization, _>(timeout_error())
            },
        )
        .unwrap_err();
        assert_eq!(calls, 2);
        assert_eq!(error.status, 408);
    }

    #[test]
    fn snapshot_request_does_not_retry_account_answers() {
        for (status, code) in [
            (403, "not_host_owner"),
            (403, "subscription_required"),
            (404, "host_not_found"),
            (503, "internal_error"),
        ] {
            let mut calls = 0;
            let error = request_authorization_snapshot(
                Duration::from_millis(50),
                || false,
                |_| {
                    calls += 1;
                    Err::<HostAuthorization, _>(AuthorizationError {
                        status,
                        code: code.to_string(),
                        message: "Refused".to_string(),
                    })
                },
            )
            .unwrap_err();
            assert_eq!(calls, 1, "answered {status} {code} must not retry");
            assert_eq!(error.status, status);
            assert_eq!(error.code, code);
        }
    }

    #[test]
    fn snapshot_request_does_not_retry_after_stop() {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_flag = stopped.clone();
        let attempt_flag = stopped.clone();
        let mut calls = 0;
        let error = request_authorization_snapshot(
            Duration::from_millis(50),
            move || stop_flag.load(Ordering::SeqCst),
            |_| {
                calls += 1;
                attempt_flag.store(true, Ordering::SeqCst);
                Err::<HostAuthorization, _>(timeout_error())
            },
        )
        .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.status, 408);
    }

    #[test]
    fn ensure_fresh_decides_on_a_recent_answer_and_checks_when_stale() {
        let _guard = crate::remote_sessions::test_lock();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization(true, true, vec![], vec![])));
        let mut config = config();
        config.poll_interval_ms = 50;
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            Arc::new(FakeTrust::default()),
            config,
        )
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));

        poller.ensure_fresh(1_000);
        assert_eq!(client.fetches(), 1);
        assert!(poller.available(1_000));

        monotonic.store(49, Ordering::SeqCst);
        poller.ensure_fresh(1_010);
        assert_eq!(client.fetches(), 1);

        monotonic.store(50, Ordering::SeqCst);
        poller.ensure_fresh(2_000);
        assert_eq!(client.fetches(), 2);
    }

    #[test]
    fn paid_lease_requires_a_snapshot_that_confirms_commercial_enforcement() {
        let _guard = crate::remote_sessions::test_lock();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization_with_billing(Some(true))));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));

        assert!(!poller.paid_available(1_000));
        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert!(poller.available(1_000));
        assert!(poller.paid_available(1_000));
        assert!(poller.paid_available(1_000 + REMOTE_AUTHORIZATION_LEASE_MS - 1));
        assert!(!poller.paid_available(1_000 + REMOTE_AUTHORIZATION_LEASE_MS));

        monotonic.store(0, Ordering::SeqCst);
        client.set(Ok(authorization_with_billing(Some(false))));
        assert_eq!(poller.check_once(2_000), CheckOutcome::Granted);
        assert!(poller.available(2_000));
        assert!(!poller.paid_available(2_000));

        client.set(Ok(authorization_with_billing(None)));
        assert_eq!(poller.check_once(3_000), CheckOutcome::Granted);
        assert!(poller.available(3_000));
        assert!(!poller.paid_available(3_000));
    }

    #[test]
    fn unverified_paid_cutover_clears_a_free_lease_without_retiring_trust_or_backing_off() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let client = FakeClient::new(Ok(authorization_with_billing(Some(false))));
        let trust = Arc::new(FakeTrust::default());
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            trust.clone(),
            config(),
        );
        let (_id, mut rx) = remote_sessions::add("owner-device", "owner", "relay", u64::MAX);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert!(!poller.paid_available(1_000));
        client.set(Err(AuthorizationError {
            status: 503,
            code: "billing_unavailable".to_string(),
            message: "Subscription verification is temporarily unavailable".to_string(),
        }));
        assert_eq!(poller.check_once(1_500), CheckOutcome::Refused);
        assert!(!poller.available(1_500));
        assert_eq!(
            rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                REMOTE_SESSION_RESTART_CLOSE_CODE,
                "Remote authorization unavailable"
            ))
        );
        assert!(!trust.disabled.load(Ordering::SeqCst));
        assert_eq!(poller.next_delay_ms(), Some(10));

        client.set(Ok(authorization_with_billing(Some(true))));
        assert_eq!(poller.check_once(2_000), CheckOutcome::Granted);
        assert!(poller.paid_available(2_000));
        assert_eq!(poller.next_delay_ms(), Some(10));
    }

    #[test]
    fn paid_lease_lapses_through_a_billing_outage_without_retiring_trust() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let client = FakeClient::new(Ok(authorization_with_billing(Some(true))));
        let trust = Arc::new(FakeTrust::default());
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            trust.clone(),
            config(),
        );
        let (_id, mut rx) = remote_sessions::add("owner-device", "owner", "relay", u64::MAX);

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        assert!(poller.paid_available(1_000));
        client.set(Err(AuthorizationError {
            status: 503,
            code: "billing_unavailable".to_string(),
            message: "Subscription verification is temporarily unavailable".to_string(),
        }));
        assert_eq!(poller.check_once(2_000), CheckOutcome::Failed);
        assert!(poller.paid_available(2_000));
        assert!(rx.try_recv().is_err());

        poller.expire_if_due(1_000 + REMOTE_AUTHORIZATION_LEASE_MS);
        assert!(!poller.paid_available(1_000 + REMOTE_AUTHORIZATION_LEASE_MS));
        assert_eq!(
            rx.try_recv().ok(),
            Some(remote_sessions::SessionClose::new(
                REMOTE_SESSION_RESTART_CLOSE_CODE,
                "Remote authorization unavailable"
            ))
        );
        assert!(!trust.disabled.load(Ordering::SeqCst));
    }

    #[test]
    fn billing_policy_listener_sees_snapshot_flags_and_billing_answers() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let signals = Arc::new(Mutex::new(Vec::<bool>::new()));
        let observed = signals.clone();
        let client = FakeClient::new(Ok(authorization_with_billing(Some(false))));
        let mut poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_billing_policy(move |enforced| {
            observed.lock().unwrap().push(enforced);
        });

        assert_eq!(poller.check_once(1_000), CheckOutcome::Granted);
        client.set(Err(AuthorizationError {
            status: 403,
            code: "subscription_required".to_string(),
            message: "The host owner's remote subscription is required".to_string(),
        }));
        assert_eq!(poller.check_once(2_000), CheckOutcome::Refused);
        client.set(Err(AuthorizationError {
            status: 503,
            code: "billing_unavailable".to_string(),
            message: "Subscription verification is temporarily unavailable".to_string(),
        }));
        assert_eq!(poller.check_once(3_000), CheckOutcome::Refused);
        client.set(Ok(authorization_with_billing(None)));
        assert_eq!(poller.check_once(4_000), CheckOutcome::Granted);
        assert_eq!(*signals.lock().unwrap(), vec![false, true, true]);
    }

    #[test]
    fn paid_admission_guard_requires_both_a_live_and_paid_lease_when_enforced() {
        let _guard = crate::remote_sessions::test_lock();
        let _state = crate::remote_sessions::RemoteAdmissionResetGuard::new();
        let monotonic = Arc::new(AtomicU64::new(0));
        let clock = monotonic.clone();
        let client = FakeClient::new(Ok(authorization_with_billing(Some(false))));
        let poller = AuthorizationPoller::new(
            "host-1".to_string(),
            client.clone(),
            Arc::new(FakeTrust::default()),
            config(),
        )
        .with_monotonic_now(Arc::new(move || clock.load(Ordering::SeqCst)));
        let poller = Arc::new(Mutex::new(poller));
        let admission = AuthorizationAdmissionHandle::new(poller.clone());
        assert!(!admission.admits_remote());

        let now = now_ms();
        {
            let mut guard = lock_poller(&poller);
            assert_eq!(guard.check_once(now), CheckOutcome::Granted);
        }
        assert!(admission.admits_remote());
        assert!(!admission.paid_available());

        let release = remote_sessions::register_admission_guard(
            remote_sessions::AdmissionGuard::new("https://account.example", {
                let admission = admission.clone();
                move || admission.paid_available()
            })
            .with_prepare({
                let admission = admission.clone();
                move || admission.ensure_fresh()
            }),
        );
        remote_sessions::set_remote_billing_enforced(true);
        assert!(!admission.admits_remote());

        client.set(Ok(authorization_with_billing(Some(true))));
        {
            let mut guard = lock_poller(&poller);
            assert_eq!(guard.check_once(now + 1), CheckOutcome::Granted);
        }
        assert!(admission.admits_remote());
        drop(release);
        assert!(!admission.admits_remote());

        remote_sessions::set_remote_billing_enforced(false);
        assert!(admission.admits_remote());
    }
}
