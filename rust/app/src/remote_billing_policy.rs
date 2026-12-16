//! Public deployment billing policy, port of upstream remoteBillingPolicy.ts.
//!
//! The deployment's commercial-policy flag is learned both from authenticated
//! host authorization snapshots and from the unauthenticated public
//! `/api/v1/instance` discovery endpoint. It is persisted per issuing authority
//! in a private state file so a true policy survives restarts and account
//! logout, while a false proof expires after sixty seconds unless refreshed.
//! Neither source grants paid access: paid admission still needs the account
//! mediated admission guard.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::remote_sessions::{
    self, GlobalBillingPolicy, GlobalBillingPolicyRelease, REMOTE_SESSION_RESTART_CLOSE_CODE,
};

/// Maximum age of a false (disabled) proof before admission treats the policy
/// as unknown and therefore enforced while `required`.
pub const MAX_FALSE_POLICY_AGE_MS: u64 = 60_000;
/// Bound on one public instance discovery request.
pub const REFRESH_TIMEOUT_MS: u64 = 2_000;
/// Default polling cadence while remote access is active.
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 15_000;
/// A disabled policy on the authenticated path requires a real clock.
pub const POLICY_CLOCK_ERROR: &str = "A disabled remote billing policy requires a valid clock";
/// Close reason when paid admission is refused.
pub const BILLING_POLICY_REQUIRES_AUTHORIZATION: &str =
    "Remote billing policy requires authorization";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyHint {
    pub api_issuer: String,
    pub enforced: bool,
    pub checked_at: i64,
}

impl PolicyHint {
    fn to_json(&self) -> Value {
        json!({
            "apiIssuer": self.api_issuer,
            "enforced": self.enforced,
            "checkedAt": self.checked_at,
        })
    }

    fn from_json(value: &Value, expected_issuer: &str) -> Option<Self> {
        let object = value.as_object()?;
        let api_issuer = object.get("apiIssuer")?.as_str()?;
        if api_issuer != expected_issuer {
            return None;
        }
        let enforced = object.get("enforced")?.as_bool()?;
        let checked = object.get("checkedAt")?.as_f64()?;
        if !checked.is_finite() || checked < 0.0 || checked > i64::MAX as f64 {
            return None;
        }
        Some(Self {
            api_issuer: api_issuer.to_string(),
            enforced,
            checked_at: checked as i64,
        })
    }
}

fn policy_write_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

type LivePolicy = Weak<PolicyRuntime>;

fn live_policies() -> &'static Mutex<HashMap<PathBuf, LivePolicy>> {
    static POLICIES: OnceLock<Mutex<HashMap<PathBuf, LivePolicy>>> = OnceLock::new();
    POLICIES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn process_monotonic_now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn wall_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Per-authority policy file: the issuing authority is hashed so independent
/// deployments retain their own hint across switching and signing out.
pub fn policy_file_path(state_dir: &Path, account_url: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(
        crate::account::account_api_issuer(account_url).as_bytes(),
    );
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    state_dir.join(format!("remote-billing-policy-{hex}.json"))
}

fn write_hint(path: &Path, hint: &PolicyHint) -> Result<(), String> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create billing policy directory: {error}"))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("remote-billing-policy.json");
    let temp = path.with_file_name(format!(
        "{file_name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let body = hint.to_json().to_string();
    let write_result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp)
            .map_err(|error| format!("Failed to create billing policy file: {error}"))?;
        file.write_all(body.as_bytes())
            .map_err(|error| format!("Failed to write billing policy file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Failed to sync billing policy file: {error}"))?;
        drop(file);
        std::fs::rename(&temp, path)
            .map_err(|error| format!("Failed to publish billing policy file: {error}"))
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    write_result
}

fn read_hint(path: &Path, expected_issuer: &str) -> Option<PolicyHint> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    PolicyHint::from_json(&value, expected_issuer)
}

/// Records a deployment billing policy hint from an authenticated snapshot or
/// refusal. The hint is persisted independently of login. With `requested_at`
/// (the monotonic start of the authenticated request) a running policy adopts
/// it as its latest read, and uses it to fence older false answers.
pub fn record_remote_billing_policy_hint(
    state_dir: &Path,
    account_url: &str,
    enforced: bool,
    checked_at: Option<i64>,
    requested_at: Option<u64>,
) -> Result<(), String> {
    let mut checked = checked_at.unwrap_or_else(wall_now_ms);
    if checked < 0 {
        if !enforced {
            return Err(POLICY_CLOCK_ERROR.to_string());
        }
        checked = 0;
    }
    let api_issuer = crate::account::account_api_issuer(account_url);
    let path = policy_file_path(state_dir, account_url);
    let hint = PolicyHint {
        api_issuer,
        enforced,
        checked_at: checked,
    };
    let _write = policy_write_lock()
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let live = live_policies()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&path)
        .and_then(Weak::upgrade);
    if let (Some(runtime), Some(requested_at)) = (live, requested_at) {
        return runtime.adopt(&hint, requested_at, &|| write_hint(&path, &hint));
    }
    write_hint(&path, &hint)
}

struct PolicyState {
    stopped: bool,
    hint: Option<PolicyHint>,
    false_deadline_mono_ms: u64,
    last_clock_ms: i64,
    next_poll_after_ms: u64,
    attempt_started_at: Option<u64>,
    settled_attempt_started_at: Option<u64>,
    newest_true_requested_at: Option<u64>,
    expiry_deadline_mono_ms: Option<u64>,
    refresh_in_flight: bool,
}

struct PolicyCore {
    inner: Mutex<PolicyState>,
    wake: Condvar,
}

impl PolicyCore {
    fn lock(&self) -> std::sync::MutexGuard<'_, PolicyState> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }
}

fn elapsed_ms(started_at: Option<u64>, mono_now: u64) -> u64 {
    match started_at {
        Some(started) => mono_now.saturating_sub(started),
        None => u64::MAX,
    }
}

fn jitter_shorter(ms: u64) -> u64 {
    let mut bytes = [0u8; 8];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut bytes);
    let fraction = (u64::from_le_bytes(bytes) % 1_000) as u64;
    ms.saturating_sub(ms.saturating_mul(fraction) / 10_000)
}

fn compute_enforced(
    state: &mut PolicyState,
    required: bool,
    now_ms: i64,
    mono_ms: u64,
) -> bool {
    if state.hint.as_ref().is_some_and(|hint| hint.enforced) {
        return true;
    }
    if !required {
        return false;
    }
    let invalid = match state.hint.as_ref() {
        None => true,
        Some(hint) => {
            let age = now_ms as i128 - hint.checked_at as i128;
            age < 0
                || age >= MAX_FALSE_POLICY_AGE_MS as i128
                || now_ms < state.last_clock_ms
                || mono_ms >= state.false_deadline_mono_ms
        }
    };
    state.last_clock_ms = now_ms;
    if invalid {
        state.false_deadline_mono_ms = 0;
    }
    invalid
}

fn reset_false_deadline(state: &mut PolicyState, now_ms: i64, mono_ms: u64) {
    state.last_clock_ms = now_ms;
    state.false_deadline_mono_ms = match state.hint.as_ref() {
        Some(hint) => {
            let age = now_ms as i128 - hint.checked_at as i128;
            if age >= 0 && age < MAX_FALSE_POLICY_AGE_MS as i128 {
                mono_ms.saturating_add((MAX_FALSE_POLICY_AGE_MS as i128 - age) as u64)
            } else {
                0
            }
        }
        None => 0,
    };
}

type PolicyNow = Arc<dyn Fn() -> i64 + Send + Sync>;
type PolicyMonotonicNow = Arc<dyn Fn() -> u64 + Send + Sync>;
type PolicyFetch = Arc<dyn Fn() -> Result<Option<bool>, String> + Send + Sync>;

struct PolicyRuntime {
    core: PolicyCore,
    api_issuer: String,
    policy_path: PathBuf,
    required: bool,
    poll_interval_ms: u64,
    poll_while_idle: bool,
    now: PolicyNow,
    monotonic_now: PolicyMonotonicNow,
    fetch_instance: PolicyFetch,
}

impl PolicyRuntime {
    fn enforced(&self) -> bool {
        let now_ms = (self.now)();
        let mono_ms = (self.monotonic_now)();
        let mut state = self.core.lock();
        compute_enforced(&mut state, self.required, now_ms, mono_ms)
    }

    fn reset_false_deadline_locked(&self, state: &mut PolicyState) {
        let now_ms = (self.now)();
        let mono_ms = (self.monotonic_now)();
        reset_false_deadline(state, now_ms, mono_ms);
    }

    fn ensure_fresh(&self) {
        let mono_ms = (self.monotonic_now)();
        let mut state = self.core.lock();
        if state.stopped {
            return;
        }
        if state.refresh_in_flight {
            if elapsed_ms(state.settled_attempt_started_at, mono_ms)
                < self.poll_interval_ms + REFRESH_TIMEOUT_MS
            {
                return;
            }
            while state.refresh_in_flight && !state.stopped {
                state = self
                    .core
                    .wake
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner());
            }
            return;
        }
        let fresh =
            elapsed_ms(state.attempt_started_at, mono_ms) < self.poll_interval_ms;
        drop(state);
        if !fresh {
            self.refresh();
        }
    }

    fn enforce_admission(&self) {
        if self.core.lock().stopped {
            return;
        }
        if !remote_sessions::can_admit_remote_session() {
            remote_sessions::close_all_with(
                BILLING_POLICY_REQUIRES_AUTHORIZATION,
                REMOTE_SESSION_RESTART_CLOSE_CODE,
            );
        }
        let now_ms = (self.now)();
        let mono_ms = (self.monotonic_now)();
        let mut state = self.core.lock();
        if state.stopped {
            return;
        }
        let enforced = compute_enforced(&mut state, self.required, now_ms, mono_ms);
        let delay = if self.required
            && state.hint.as_ref().is_some_and(|hint| !hint.enforced)
            && !enforced
        {
            let hint = state.hint.as_ref().expect("hint checked above");
            let until_wall =
                hint.checked_at as i128 + MAX_FALSE_POLICY_AGE_MS as i128 - now_ms as i128;
            let until_mono = state.false_deadline_mono_ms as i128 - mono_ms as i128;
            Some(until_wall.min(until_mono).max(1) as u64)
        } else {
            None
        };
        state.expiry_deadline_mono_ms = delay.map(|delay| mono_ms.saturating_add(delay));
        drop(state);
        self.core.wake.notify_all();
    }

    fn refresh(&self) {
        self.enforce_admission();
        let policy_revision = remote_sessions::billing_policy_revision();
        let started_at = {
            let mut state = self.core.lock();
            if state.stopped {
                return;
            }
            if state.refresh_in_flight {
                while state.refresh_in_flight && !state.stopped {
                    state = self
                        .core
                        .wake
                        .wait(state)
                        .unwrap_or_else(|error| error.into_inner());
                }
                return;
            }
            let started = (self.monotonic_now)();
            state.refresh_in_flight = true;
            state.next_poll_after_ms = jitter_shorter(self.poll_interval_ms);
            state.attempt_started_at = Some(
                state
                    .attempt_started_at
                    .map_or(started, |previous| previous.max(started)),
            );
            self.core.wake.notify_all();
            started
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (self.fetch_instance)()
        }))
        .unwrap_or_else(|_| Err("Remote billing policy request failed".to_string()));
        self.apply_refresh_result(&result, policy_revision, started_at);
        {
            let mut state = self.core.lock();
            state.refresh_in_flight = false;
            state.settled_attempt_started_at = Some(
                state
                    .settled_attempt_started_at
                    .map_or(started_at, |previous| previous.max(started_at)),
            );
            self.core.wake.notify_all();
        }
        self.enforce_admission();
    }

    fn apply_refresh_result(
        &self,
        result: &Result<Option<bool>, String>,
        policy_revision: u64,
        started_at: u64,
    ) {
        let Ok(Some(enforced)) = result else {
            return;
        };
        let enforced = *enforced;
        let clock = (self.now)();
        if clock < 0 && !enforced {
            return;
        }
        let checked_at = if clock >= 0 { clock } else { 0 };
        let next = PolicyHint {
            api_issuer: self.api_issuer.clone(),
            enforced,
            checked_at,
        };
        if next.enforced {
            {
                let mut state = self.core.lock();
                if state.stopped {
                    return;
                }
                state.newest_true_requested_at = Some(
                    state
                        .newest_true_requested_at
                        .map_or(started_at, |previous| previous.max(started_at)),
                );
                state.hint = Some(next.clone());
            }
            self.enforce_admission();
        }
        let saved = {
            let _write = policy_write_lock()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let revision_now = remote_sessions::billing_policy_revision();
            let skip = {
                let state = self.core.lock();
                state.stopped
                    || (!next.enforced
                        && (revision_now != policy_revision
                            || state
                                .newest_true_requested_at
                                .is_some_and(|newest| started_at < newest)))
            };
            if skip {
                false
            } else {
                write_hint(&self.policy_path, &next).is_ok()
            }
        };
        if !saved {
            return;
        }
        let revision_now = remote_sessions::billing_policy_revision();
        let (stopped, stale_after) = {
            let state = self.core.lock();
            (
                state.stopped,
                !next.enforced
                    && (revision_now != policy_revision
                        || state
                            .newest_true_requested_at
                            .is_some_and(|newest| started_at < newest)),
            )
        };
        if stopped || stale_after {
            return;
        }
        {
            let mut state = self.core.lock();
            state.hint = Some(next.clone());
            self.reset_false_deadline_locked(&mut state);
        }
        if !next.enforced {
            remote_sessions::set_remote_billing_enforced(false);
        }
        self.enforce_admission();
    }

    fn adopt(
        &self,
        next: &PolicyHint,
        requested_at: u64,
        persist: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        {
            let state = self.core.lock();
            if state.stopped || next.api_issuer != self.api_issuer {
                return Ok(());
            }
            if !next.enforced
                && state
                    .newest_true_requested_at
                    .is_some_and(|newest| requested_at < newest)
            {
                return Ok(());
            }
        }
        persist()?;
        if self.core.lock().stopped {
            return Ok(());
        }
        if next.enforced {
            {
                let mut state = self.core.lock();
                if state.stopped {
                    return Ok(());
                }
                state.newest_true_requested_at = Some(
                    state
                        .newest_true_requested_at
                        .map_or(requested_at, |previous| previous.max(requested_at)),
                );
                state.hint = Some(next.clone());
            }
            self.enforce_admission();
        } else {
            {
                let mut state = self.core.lock();
                if state.stopped {
                    return Ok(());
                }
                if state
                    .newest_true_requested_at
                    .is_some_and(|newest| requested_at < newest)
                {
                    return Ok(());
                }
                state.hint = Some(next.clone());
                self.reset_false_deadline_locked(&mut state);
            }
            self.enforce_admission();
        }
        {
            let mut state = self.core.lock();
            if state.stopped {
                return Ok(());
            }
            state.settled_attempt_started_at = Some(
                state
                    .settled_attempt_started_at
                    .map_or(requested_at, |previous| previous.max(requested_at)),
            );
            state.next_poll_after_ms = jitter_shorter(self.poll_interval_ms);
            state.attempt_started_at = Some(
                state
                    .attempt_started_at
                    .map_or(requested_at, |previous| previous.max(requested_at)),
            );
            self.core.wake.notify_all();
        }
        Ok(())
    }
}

fn spawn_poll_thread(runtime: &Arc<PolicyRuntime>) -> std::thread::JoinHandle<()> {
    let runtime = runtime.clone();
    std::thread::spawn(move || {
        runtime.refresh();
        loop {
            let mut state = runtime.core.lock();
            if state.stopped {
                break;
            }
            let mono = (runtime.monotonic_now)();
            let allowed =
                runtime.poll_while_idle || remote_sessions::remote_connections_open();
            let poll_due = allowed.then(|| {
                state
                    .attempt_started_at
                    .map_or(0, |started| started.saturating_add(state.next_poll_after_ms))
            });
            let mut wait_ms: Option<u64> = None;
            for due in [poll_due, state.expiry_deadline_mono_ms]
                .into_iter()
                .flatten()
            {
                let delta = due.saturating_sub(mono);
                wait_ms = Some(wait_ms.map_or(delta, |current| current.min(delta)));
            }
            state = if let Some(wait_ms) = wait_ms {
                runtime
                    .core
                    .wake
                    .wait_timeout(state, Duration::from_millis(wait_ms))
                    .unwrap_or_else(|error| error.into_inner())
                    .0
            } else {
                runtime
                    .core
                    .wake
                    .wait(state)
                    .unwrap_or_else(|error| error.into_inner())
            };
            let stopped = state.stopped;
            let mono = (runtime.monotonic_now)();
            let allowed =
                runtime.poll_while_idle || remote_sessions::remote_connections_open();
            let refresh_due = allowed
                && state
                    .attempt_started_at
                    .map_or(true, |started| {
                        mono >= started.saturating_add(state.next_poll_after_ms)
                    });
            let expiry_due = state
                .expiry_deadline_mono_ms
                .is_some_and(|deadline| mono >= deadline);
            drop(state);
            if stopped {
                break;
            }
            if expiry_due {
                runtime.enforce_admission();
            }
            if refresh_due {
                runtime.refresh();
            }
        }
    })
}

pub struct RemoteBillingPolicyOptions {
    pub state_dir: PathBuf,
    pub account_url: String,
    pub required: bool,
    pub poll_interval_ms: Option<u64>,
    pub poll_while_idle: bool,
    pub now: Option<PolicyNow>,
    pub monotonic_now: Option<PolicyMonotonicNow>,
    pub fetch_instance: Option<PolicyFetch>,
}

impl RemoteBillingPolicyOptions {
    pub fn basic(state_dir: PathBuf, account_url: String, required: bool) -> Self {
        Self {
            state_dir,
            account_url,
            required,
            poll_interval_ms: None,
            poll_while_idle: false,
            now: None,
            monotonic_now: None,
            fetch_instance: None,
        }
    }
}

/// Handle for one running deployment billing policy. Dropping or stopping it
/// restores the enforced flag and unregisters the global policy.
pub struct RemoteBillingPolicy {
    runtime: Arc<PolicyRuntime>,
    release: Mutex<Option<GlobalBillingPolicyRelease>>,
    subscription: Mutex<Option<remote_sessions::ConnectionOpenedSubscription>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl RemoteBillingPolicy {
    pub fn start(options: RemoteBillingPolicyOptions) -> Self {
        let api_issuer = crate::account::account_api_issuer(&options.account_url);
        let policy_path = policy_file_path(&options.state_dir, &options.account_url);
        let hint = read_hint(&policy_path, &api_issuer);
        let now: PolicyNow = options.now.unwrap_or_else(|| Arc::new(wall_now_ms));
        let monotonic_now: PolicyMonotonicNow = options
            .monotonic_now
            .unwrap_or_else(|| Arc::new(process_monotonic_now_ms));
        let fetch_instance: PolicyFetch = options.fetch_instance.unwrap_or_else(|| {
            let account_url = options.account_url.clone();
            Arc::new(move || {
                let client = crate::account::AccountClient::new(&account_url);
                client
                    .fetch_remote_billing_enforced(Duration::from_millis(REFRESH_TIMEOUT_MS))
                    .map_err(|error| format!("{}: {}", error.code(), error.message()))
            })
        });
        let poll_interval_ms = options
            .poll_interval_ms
            .unwrap_or(DEFAULT_POLL_INTERVAL_MS)
            .clamp(100, MAX_FALSE_POLICY_AGE_MS);
        let mut state = PolicyState {
            stopped: false,
            hint,
            false_deadline_mono_ms: 0,
            last_clock_ms: 0,
            next_poll_after_ms: poll_interval_ms,
            attempt_started_at: None,
            settled_attempt_started_at: None,
            newest_true_requested_at: None,
            expiry_deadline_mono_ms: None,
            refresh_in_flight: false,
        };
        reset_false_deadline(&mut state, now(), monotonic_now());
        let runtime = Arc::new(PolicyRuntime {
            core: PolicyCore {
                inner: Mutex::new(state),
                wake: Condvar::new(),
            },
            api_issuer: api_issuer.clone(),
            policy_path: policy_path.clone(),
            required: options.required,
            poll_interval_ms,
            poll_while_idle: options.poll_while_idle,
            now,
            monotonic_now,
            fetch_instance,
        });
        live_policies()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(policy_path, Arc::downgrade(&runtime));
        let release = remote_sessions::register_global_billing_policy(
            GlobalBillingPolicy::new(api_issuer, {
                let runtime = Arc::downgrade(&runtime);
                move || {
                    runtime
                        .upgrade()
                        .map(|runtime| runtime.enforced())
                        .unwrap_or(false)
                }
            })
            .with_ensure_fresh({
                let runtime = Arc::downgrade(&runtime);
                move || {
                    if let Some(runtime) = runtime.upgrade() {
                        runtime.ensure_fresh();
                    }
                }
            }),
        );
        let subscription = remote_sessions::on_connection_opened({
            let runtime = Arc::downgrade(&runtime);
            move || {
                if let Some(runtime) = runtime.upgrade() {
                    runtime.core.wake.notify_all();
                }
            }
        });
        runtime.enforce_admission();
        let thread = spawn_poll_thread(&runtime);
        Self {
            runtime,
            release: Mutex::new(Some(release)),
            subscription: Mutex::new(Some(subscription)),
            thread: Mutex::new(Some(thread)),
        }
    }

    #[allow(dead_code)]
    pub fn refresh(&self) {
        self.runtime.refresh();
    }

    #[allow(dead_code)]
    pub fn enforced(&self) -> bool {
        self.runtime.enforced()
    }

    pub fn stop(&self) {
        if self.runtime.core.lock().stopped {
            return;
        }
        if remote_sessions::remote_billing_enforced() {
            remote_sessions::set_remote_billing_enforced(true);
        }
        {
            let mut state = self.runtime.core.lock();
            state.stopped = true;
            self.runtime.core.wake.notify_all();
        }
        {
            let mut policies = live_policies()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let same = policies
                .get(&self.runtime.policy_path)
                .is_some_and(|live| live.as_ptr() == Arc::as_ptr(&self.runtime));
            if same {
                policies.remove(&self.runtime.policy_path);
            }
        }
        self.subscription
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        let release = self
            .release
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        drop(release);
    }
}

impl Drop for RemoteBillingPolicy {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts the single process-wide public billing policy at server startup,
/// restoring any persisted account-file hint first, matching upstream main.ts.
pub fn spawn_default() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    let account_url = crate::account::configured_account_url();
    if let Some(enforced) = crate::account::stored_remote_billing_policy(&account_url) {
        remote_sessions::set_remote_billing_enforced(enforced);
    }
    let required = std::env::var("SYNARA_REMOTE_BILLING_POLICY_REQUIRED")
        .ok()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let mut options = RemoteBillingPolicyOptions::basic(
        crate::account::account_state_dir(),
        account_url,
        required,
    );
    options.poll_while_idle = false;
    static POLICY: OnceLock<RemoteBillingPolicy> = OnceLock::new();
    let _ = POLICY.set(RemoteBillingPolicy::start(options));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64};

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "synara-billing-policy-{name}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn policy_file_is_scoped_by_issuing_authority_and_round_trips_exact_keys() {
        let dir = temp_dir("file");
        let path = policy_file_path(&dir, "http://127.0.0.1:1234");
        assert!(path
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("remote-billing-policy-"));
        record_remote_billing_policy_hint(
            &dir,
            "http://127.0.0.1:1234",
            true,
            Some(42),
            None,
        )
        .unwrap();
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut keys: Vec<&String> = stored.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, vec!["apiIssuer", "checkedAt", "enforced"]);
        assert_eq!(stored["enforced"], json!(true));
        assert_eq!(stored["checkedAt"], json!(42));
        let other = policy_file_path(&dir, "http://127.0.0.1:1234/other");
        assert_ne!(path, other);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_hint_requires_valid_clock_and_stale_issuer_is_ignored() {
        let dir = temp_dir("clock");
        let error = record_remote_billing_policy_hint(
            &dir,
            "http://127.0.0.1:1",
            false,
            Some(-1),
            None,
        )
        .unwrap_err();
        assert_eq!(error, POLICY_CLOCK_ERROR);
        record_remote_billing_policy_hint(&dir, "http://127.0.0.1:1", true, Some(-5), None)
            .unwrap();
        let path = policy_file_path(&dir, "http://127.0.0.1:1");
        let issuer = crate::account::account_api_issuer("http://127.0.0.1:1");
        let hint = read_hint(&path, &issuer).unwrap();
        assert_eq!(hint.checked_at, 0);
        assert!(read_hint(&path, "http://127.0.0.1:2/api/v1").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn required_policy_is_enforced_on_missing_or_outage_and_false_proof_expires() {
        let _guard = remote_sessions::test_lock();
        let _state = remote_sessions::RemoteAdmissionResetGuard::new();
        let dir = temp_dir("freshness");
        let clock = Arc::new(AtomicU64::new(1_000));
        let clock_for_now = clock.clone();
        let mono = Arc::new(AtomicU64::new(0));
        let mono_for_now = mono.clone();
        let flagged = Arc::new(Mutex::new(Some(false)));
        let flag_fetch = flagged.clone();
        let mut options = RemoteBillingPolicyOptions::basic(
            dir.clone(),
            "http://127.0.0.1:9".to_string(),
            true,
        );
        options.poll_interval_ms = Some(60_000);
        options.now = Some(Arc::new(move || clock_for_now.load(Ordering::SeqCst) as i64));
        options.monotonic_now = Some(Arc::new(move || mono_for_now.load(Ordering::SeqCst)));
        options.fetch_instance = Some(Arc::new(move || Ok(*flag_fetch.lock().unwrap())));
        let policy = RemoteBillingPolicy::start(options);
        policy.refresh();
        assert!(!remote_sessions::remote_billing_enforced());
        assert!(remote_sessions::can_admit_remote_session());

        // After the false proof ages out, required admission closes.
        clock.store(60_999, Ordering::SeqCst);
        assert!(!remote_sessions::remote_billing_enforced());
        clock.store(61_000, Ordering::SeqCst);
        assert!(remote_sessions::remote_billing_enforced());
        assert!(!remote_sessions::can_admit_remote_session());

        // A fresh false proof restores the unenforced state.
        *flagged.lock().unwrap() = Some(false);
        policy.refresh();
        assert!(!remote_sessions::remote_billing_enforced());
        assert!(remote_sessions::can_admit_remote_session());

        // An older false response cannot extend a proof after a clock rollback.
        clock.store(60_999, Ordering::SeqCst);
        assert!(remote_sessions::remote_billing_enforced());
        policy.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn not_required_hosts_never_enforce_on_missing_or_expired_proof() {
        let _guard = remote_sessions::test_lock();
        let _state = remote_sessions::RemoteAdmissionResetGuard::new();
        let dir = temp_dir("optional");
        let mut options = RemoteBillingPolicyOptions::basic(
            dir.clone(),
            "http://127.0.0.1:10".to_string(),
            false,
        );
        options.poll_interval_ms = Some(60_000);
        options.fetch_instance = Some(Arc::new(|| Ok(None)));
        let policy = RemoteBillingPolicy::start(options);
        policy.refresh();
        assert!(!policy.enforced());
        assert!(remote_sessions::can_admit_remote_session());
        policy.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn live_policy_adopts_newer_false_hints_and_fences_older_ones() {
        let _guard = remote_sessions::test_lock();
        let _state = remote_sessions::RemoteAdmissionResetGuard::new();
        let dir = temp_dir("adopt");
        let clock = Arc::new(AtomicU64::new(10_000));
        let clock_for_now = clock.clone();
        let mono = Arc::new(AtomicU64::new(1_000));
        let mono_for_now = mono.clone();
        let fetched = Arc::new(AtomicBool::new(true));
        let fetch_flag = fetched.clone();
        let mut options = RemoteBillingPolicyOptions::basic(
            dir.clone(),
            "http://127.0.0.1:11".to_string(),
            false,
        );
        options.poll_interval_ms = Some(60_000);
        options.now = Some(Arc::new(move || clock_for_now.load(Ordering::SeqCst) as i64));
        options.monotonic_now = Some(Arc::new(move || mono_for_now.load(Ordering::SeqCst)));
        options.fetch_instance = Some(Arc::new(move || Ok(Some(fetch_flag.load(Ordering::SeqCst)))));
        let policy = RemoteBillingPolicy::start(options);
        policy.refresh();
        assert!(remote_sessions::remote_billing_enforced());

        // An authenticated false requested before the newest public true is stale.
        let before_true = mono.load(Ordering::SeqCst) - 1;
        record_remote_billing_policy_hint(
            &dir,
            "http://127.0.0.1:11",
            false,
            None,
            Some(before_true),
        )
        .unwrap();
        assert!(remote_sessions::remote_billing_enforced());

        // A later authenticated false is adopted without waiting for a public read.
        record_remote_billing_policy_hint(
            &dir,
            "http://127.0.0.1:11",
            false,
            None,
            Some(mono.load(Ordering::SeqCst)),
        )
        .unwrap();
        assert!(!remote_sessions::remote_billing_enforced());

        // A published true hint replaces the false proof and persists it.
        record_remote_billing_policy_hint(&dir, "http://127.0.0.1:11", true, None, None).unwrap();
        let hint = read_hint(
            &policy_file_path(&dir, "http://127.0.0.1:11"),
            &crate::account::account_api_issuer("http://127.0.0.1:11"),
        )
        .unwrap();
        assert!(hint.enforced);
        policy.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn redirects_or_errors_do_not_erase_a_saved_true_policy() {
        let _guard = remote_sessions::test_lock();
        let _state = remote_sessions::RemoteAdmissionResetGuard::new();
        let dir = temp_dir("outage");
        let mut true_options = RemoteBillingPolicyOptions::basic(
            dir.clone(),
            "http://127.0.0.1:12".to_string(),
            false,
        );
        true_options.poll_interval_ms = Some(60_000);
        true_options.fetch_instance = Some(Arc::new(|| Ok(Some(true))));
        let policy = RemoteBillingPolicy::start(true_options);
        policy.refresh();
        assert!(remote_sessions::remote_billing_enforced());
        policy.stop();

        // Restart with the endpoint unavailable: the stored true hint remains.
        let mut outage_options = RemoteBillingPolicyOptions::basic(
            dir.clone(),
            "http://127.0.0.1:12".to_string(),
            false,
        );
        outage_options.poll_interval_ms = Some(60_000);
        outage_options.fetch_instance = Some(Arc::new(|| Err("redirect".to_string())));
        // Keep the test state isolated from admission reset semantics.
        let restored = RemoteBillingPolicy::start(outage_options);
        restored.refresh();
        let hint = read_hint(
            &policy_file_path(&dir, "http://127.0.0.1:12"),
            &crate::account::account_api_issuer("http://127.0.0.1:12"),
        )
        .unwrap();
        assert!(hint.enforced);
        restored.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn enforced_policy_closes_open_legacy_connections() {
        use std::sync::atomic::AtomicUsize;

        let _guard = remote_sessions::test_lock();
        let _state = remote_sessions::RemoteAdmissionResetGuard::new();
        let dir = temp_dir("legacy-close");
        let flag = Arc::new(AtomicBool::new(false));
        let fetch_flag = flag.clone();
        let mut options = RemoteBillingPolicyOptions::basic(
            dir.clone(),
            "http://127.0.0.1:13".to_string(),
            false,
        );
        options.poll_interval_ms = Some(60_000);
        options.fetch_instance = Some(Arc::new(move || {
            Ok(Some(fetch_flag.load(Ordering::SeqCst)))
        }));
        let policy = RemoteBillingPolicy::start(options);
        policy.refresh();
        assert!(!remote_sessions::remote_billing_enforced());
        let closed = Arc::new(AtomicUsize::new(0));
        let counter = closed.clone();
        let registration = remote_sessions::register_legacy_connection(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .expect("legacy connection admitted before enforcement");
        assert!(remote_sessions::remote_connections_open());

        flag.store(true, Ordering::SeqCst);
        policy.refresh();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert!(!remote_sessions::remote_connections_open());
        drop(registration);
        policy.stop();
        let _ = std::fs::remove_dir_all(dir);
    }
}
