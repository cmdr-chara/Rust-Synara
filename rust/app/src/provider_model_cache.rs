//! Provider-agnostic model catalog cache mirroring the upstream discovery
//! cache semantics: fresh hits, stale-while-revalidate, single-flight detached
//! discovery, failure replay, timeout, LRU retention, and durable snapshots.

use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const MODEL_DISCOVERY_FRESH_TTL_MS: i64 = 30 * 60_000;
pub(crate) const MODEL_DISCOVERY_STALE_TTL_MS: i64 = 24 * 60 * 60_000;
pub(crate) const MODEL_DISCOVERY_FAILURE_TTL_MS: i64 = 30_000;
pub(crate) const MODEL_DISCOVERY_TIMEOUT_MS: i64 = 45_000;
pub(crate) const MODEL_DISCOVERY_MAX_ENTRIES: usize = 64;
const MANUAL_REFRESH_MIN_INTERVAL_MS: i64 = 60_000;

pub(crate) type ModelDiscoveryResult = Result<Value, String>;
type ModelDiscoveryWork = Box<dyn FnOnce() -> ModelDiscoveryResult + Send + 'static>;

#[derive(Clone)]
struct CatalogEntry {
    result: Value,
    stored_at: i64,
}

#[derive(Clone)]
struct FailureEntry {
    result: ModelDiscoveryResult,
    stored_at: i64,
}

struct InflightState {
    result: Option<ModelDiscoveryResult>,
    timed_out: bool,
}

struct ModelInflight {
    state: Mutex<InflightState>,
    condvar: Condvar,
}

impl ModelInflight {
    fn new() -> Self {
        Self {
            state: Mutex::new(InflightState {
                result: None,
                timed_out: false,
            }),
            condvar: Condvar::new(),
        }
    }
}

struct ModelCacheState {
    catalogs: HashMap<String, CatalogEntry>,
    catalog_order: VecDeque<String>,
    failures: HashMap<String, FailureEntry>,
    failure_order: VecDeque<String>,
    inflight: HashMap<String, Arc<ModelInflight>>,
}

impl ModelCacheState {
    fn new() -> Self {
        Self {
            catalogs: HashMap::new(),
            catalog_order: VecDeque::new(),
            failures: HashMap::new(),
            failure_order: VecDeque::new(),
            inflight: HashMap::new(),
        }
    }
}

struct ModelCacheInner {
    state: Mutex<ModelCacheState>,
    persist_path: Option<PathBuf>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    fresh_ttl_ms: i64,
    stale_ttl_ms: i64,
    failure_ttl_ms: i64,
    timeout_ms: i64,
    max_entries: usize,
}

pub(crate) struct ProviderModelDiscoveryCache {
    inner: Arc<ModelCacheInner>,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn is_usable_catalog(result: &Value) -> bool {
    result
        .get("models")
        .and_then(Value::as_array)
        .is_some_and(|models| !models.is_empty())
        && result.get("error").is_none()
        && result.get("degraded").and_then(Value::as_bool) != Some(true)
}

fn remove_order(order: &mut VecDeque<String>, key: &str) {
    if let Some(index) = order.iter().position(|existing| existing == key) {
        order.remove(index);
    }
}

fn write_catalog_snapshot(path: &PathBuf, entries: Vec<Value>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({"version": 2, "entries": entries}))
            .unwrap_or_else(|_| "{\"version\":2,\"entries\":[]}".to_string())
    );
    let tmp = parent.join(format!(
        ".catalogs.{}.tmp",
        crate::orchestration_engine::uuid_v4()
    ));
    if std::fs::write(&tmp, body).is_err() {
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::rename(&tmp, path);
    }
}

impl ModelCacheInner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn timeout_error(&self) -> String {
        format!(
            "Model discovery timed out after {}s.",
            self.timeout_ms / 1000
        )
    }

    fn persist_locked(&self, state: &ModelCacheState) {
        let Some(path) = &self.persist_path else {
            return;
        };
        let entries = state
            .catalog_order
            .iter()
            .filter_map(|key| {
                state.catalogs.get(key).map(|entry| {
                    json!({
                        "key": key,
                        "result": entry.result,
                        "storedAt": entry.stored_at,
                    })
                })
            })
            .collect::<Vec<_>>();
        write_catalog_snapshot(path, entries);
    }

    fn read_catalog_locked(
        &self,
        state: &mut ModelCacheState,
        key: &str,
        at: i64,
    ) -> Option<CatalogEntry> {
        let entry = state.catalogs.get(key)?.clone();
        if at - entry.stored_at > self.stale_ttl_ms {
            state.catalogs.remove(key);
            remove_order(&mut state.catalog_order, key);
            self.persist_locked(state);
            return None;
        }
        Some(entry)
    }

    fn read_failure_locked(
        &self,
        state: &mut ModelCacheState,
        key: &str,
        at: i64,
    ) -> Option<FailureEntry> {
        let entry = state.failures.get(key)?.clone();
        if at - entry.stored_at > self.failure_ttl_ms {
            state.failures.remove(key);
            remove_order(&mut state.failure_order, key);
            return None;
        }
        Some(entry)
    }

    fn store_catalog_locked(
        &self,
        state: &mut ModelCacheState,
        key: &str,
        result: &Value,
        at: i64,
    ) {
        state.failures.remove(key);
        remove_order(&mut state.failure_order, key);
        state.catalogs.remove(key);
        remove_order(&mut state.catalog_order, key);
        let mut stored = result.clone();
        stored["cached"] = json!(false);
        state.catalogs.insert(
            key.to_string(),
            CatalogEntry {
                result: stored,
                stored_at: at,
            },
        );
        state.catalog_order.push_back(key.to_string());
        while state.catalogs.len() > self.max_entries {
            let Some(oldest) = state.catalog_order.pop_front() else {
                break;
            };
            state.catalogs.remove(&oldest);
        }
        self.persist_locked(state);
    }

    fn store_failure_locked(
        &self,
        state: &mut ModelCacheState,
        key: &str,
        result: ModelDiscoveryResult,
        at: i64,
    ) {
        state.failures.remove(key);
        remove_order(&mut state.failure_order, key);
        state.failures.insert(
            key.to_string(),
            FailureEntry {
                result,
                stored_at: at,
            },
        );
        state.failure_order.push_back(key.to_string());
        while state.failures.len() > self.max_entries {
            let Some(oldest) = state.failure_order.pop_front() else {
                break;
            };
            state.failures.remove(&oldest);
        }
    }

    fn apply_exit(&self, key: &str, result: ModelDiscoveryResult) {
        let at = self.now();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        match result {
            Ok(value) if is_usable_catalog(&value) => {
                self.store_catalog_locked(&mut state, key, &value, at);
            }
            Ok(value) => {
                // An error-free empty response is authoritative: remove the old
                // catalog, then replay the empty response briefly as a failure.
                if value.get("error").is_none()
                    && value.get("degraded").and_then(Value::as_bool) != Some(true)
                    && state.catalogs.remove(key).is_some()
                {
                    remove_order(&mut state.catalog_order, key);
                    self.persist_locked(&state);
                }
                self.store_failure_locked(&mut state, key, Ok(value), at);
            }
            Err(error) => {
                self.store_failure_locked(&mut state, key, Err(error), at);
            }
        }
    }

    fn complete_timeout(&self, key: &str, inflight: &Arc<ModelInflight>) {
        let mut inflight_state = inflight
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if inflight_state.result.is_some() || inflight_state.timed_out {
            return;
        }
        inflight_state.timed_out = true;
        inflight.condvar.notify_all();
        let timeout = self.timeout_error();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.inflight.remove(key);
        self.store_failure_locked(&mut state, key, Err(timeout), self.now());
    }

    fn complete_discovery(
        self: &Arc<Self>,
        key: &str,
        inflight: Arc<ModelInflight>,
        result: ModelDiscoveryResult,
    ) {
        let mut inflight_state = inflight
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if inflight_state.timed_out {
            return;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.inflight.remove(key);
        }
        self.apply_exit(key, result.clone());
        inflight_state.result = Some(result);
        inflight.condvar.notify_all();
    }

    fn start_discovery(
        self: &Arc<Self>,
        key: &str,
        discover: ModelDiscoveryWork,
    ) -> Arc<ModelInflight> {
        {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = state.inflight.get(key) {
                return existing.clone();
            }
        }
        let inflight = Arc::new(ModelInflight::new());
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(existing) = state.inflight.get(key) {
                return existing.clone();
            }
            state.inflight.insert(key.to_string(), inflight.clone());
        }

        let worker_inner = self.clone();
        let worker_key = key.to_string();
        let worker_inflight = inflight.clone();
        std::thread::spawn(move || {
            let result = discover();
            worker_inner.complete_discovery(&worker_key, worker_inflight, result);
        });

        let watchdog_inner = self.clone();
        let watchdog_key = key.to_string();
        let watchdog_inflight = inflight.clone();
        let timeout_ms = self.timeout_ms.max(1) as u64;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(timeout_ms));
            watchdog_inner.complete_timeout(&watchdog_key, &watchdog_inflight);
        });
        inflight
    }

    fn retain_last_good_catalog(
        &self,
        key: &str,
        result: ModelDiscoveryResult,
    ) -> ModelDiscoveryResult {
        match result {
            Ok(value) if value.get("degraded").and_then(Value::as_bool) == Some(true) => {
                let at = self.now();
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                if let Some(entry) = self.read_catalog_locked(&mut state, key, at) {
                    let mut cached = entry.result.clone();
                    cached["cached"] = json!(true);
                    Ok(cached)
                } else {
                    Ok(value)
                }
            }
            other => other,
        }
    }

    fn await_discovery(
        self: &Arc<Self>,
        key: &str,
        inflight: Arc<ModelInflight>,
    ) -> ModelDiscoveryResult {
        let started = Instant::now();
        let timeout = Duration::from_millis(self.timeout_ms.max(1) as u64);
        let mut guard = inflight
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(result) = guard.result.clone() {
                drop(guard);
                return self.retain_last_good_catalog(key, result);
            }
            if guard.timed_out {
                let error = self.timeout_error();
                drop(guard);
                return Err(error);
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                guard.timed_out = true;
                inflight.condvar.notify_all();
                let error = self.timeout_error();
                drop(guard);
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.inflight.remove(key);
                self.store_failure_locked(&mut state, key, Err(error.clone()), self.now());
                return Err(error);
            }
            let remaining = timeout - elapsed;
            let waited = inflight
                .condvar
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|error| error.into_inner());
            guard = waited.0;
        }
    }

    fn cached_result(entry: &CatalogEntry) -> Value {
        let mut cached = entry.result.clone();
        cached["cached"] = json!(true);
        cached
    }

    fn lookup(
        self: &Arc<Self>,
        key: &str,
        discover: ModelDiscoveryWork,
        refresh: Option<&str>,
    ) -> ModelDiscoveryResult {
        let at = self.now();
        if refresh.is_some() {
            let pending = {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.inflight.get(key).cloned()
            };
            if let Some(pending) = pending {
                return self.await_discovery(key, pending);
            }
            let failure = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                self.read_failure_locked(&mut state, key, at)
            };
            if let Some(failure) = failure {
                return self.retain_last_good_catalog(key, failure.result);
            }
            let fresh_window = if refresh == Some("now") {
                MANUAL_REFRESH_MIN_INTERVAL_MS
            } else {
                self.fresh_ttl_ms
            };
            let entry = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                self.read_catalog_locked(&mut state, key, at)
            };
            if let Some(entry) = entry {
                if at - entry.stored_at <= fresh_window {
                    return Ok(ModelCacheInner::cached_result(&entry));
                }
            }
            let pending = self.start_discovery(key, discover);
            return self.await_discovery(key, pending);
        }

        let mut stale_entry = None;
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(entry) = self.read_catalog_locked(&mut state, key, at) {
                if at - entry.stored_at <= self.fresh_ttl_ms {
                    return Ok(ModelCacheInner::cached_result(&entry));
                }
                stale_entry = Some(entry);
            }
        }
        if let Some(entry) = stale_entry {
            let has_failure = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                self.read_failure_locked(&mut state, key, at).is_some()
            };
            if !has_failure {
                let _ = self.start_discovery(key, discover);
            }
            return Ok(ModelCacheInner::cached_result(&entry));
        }

        let pending = {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.inflight.get(key).cloned()
        };
        if let Some(pending) = pending {
            return self.await_discovery(key, pending);
        }
        let failure = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            self.read_failure_locked(&mut state, key, at)
        };
        if let Some(failure) = failure {
            return self.retain_last_good_catalog(key, failure.result);
        }
        let pending = self.start_discovery(key, discover);
        self.await_discovery(key, pending)
    }
}

impl ProviderModelDiscoveryCache {
    fn new(
        persist_path: Option<PathBuf>,
        now: Box<dyn Fn() -> i64 + Send + Sync>,
        fresh_ttl_ms: i64,
        stale_ttl_ms: i64,
        failure_ttl_ms: i64,
        timeout_ms: i64,
        max_entries: usize,
    ) -> Self {
        let inner = Arc::new(ModelCacheInner {
            state: Mutex::new(ModelCacheState::new()),
            persist_path,
            now,
            fresh_ttl_ms,
            stale_ttl_ms,
            failure_ttl_ms,
            timeout_ms,
            max_entries,
        });
        inner.hydrate_persisted();
        Self { inner }
    }

    pub(crate) fn lookup(
        &self,
        key: &str,
        discover: ModelDiscoveryWork,
        refresh: Option<&str>,
    ) -> ModelDiscoveryResult {
        self.inner.lookup(key, discover, refresh)
    }

    #[cfg(test)]
    fn size(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .catalogs
            .len()
    }
}

impl ModelCacheInner {
    fn hydrate_persisted(self: &Arc<Self>) {
        let Some(path) = &self.persist_path else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(document) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        if document.get("version").and_then(Value::as_u64) != Some(2) {
            return;
        }
        let booted_at = self.now();
        let mut dropped = false;
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entries) = document.get("entries").and_then(Value::as_array) else {
            return;
        };
        for entry in entries {
            let Some(key) = entry.get("key").and_then(Value::as_str) else {
                dropped = true;
                continue;
            };
            let Some(result) = entry.get("result").cloned() else {
                dropped = true;
                continue;
            };
            let Some(stored_at) = entry.get("storedAt").and_then(Value::as_i64) else {
                dropped = true;
                continue;
            };
            if !is_usable_catalog(&result) || booted_at - stored_at > self.stale_ttl_ms {
                dropped = true;
                continue;
            }
            state
                .catalogs
                .insert(key.to_string(), CatalogEntry { result, stored_at });
            state.catalog_order.push_back(key.to_string());
            while state.catalogs.len() > self.max_entries {
                let Some(oldest) = state.catalog_order.pop_front() else {
                    break;
                };
                state.catalogs.remove(&oldest);
                dropped = true;
            }
        }
        if dropped {
            self.persist_locked(&state);
        }
    }
}

fn shared_cache() -> &'static ProviderModelDiscoveryCache {
    static CACHE: LazyLock<ProviderModelDiscoveryCache> = LazyLock::new(|| {
        let path = std::path::PathBuf::from(crate::todo::state_dir())
            .join("provider-models")
            .join("catalogs.json");
        ProviderModelDiscoveryCache::new(
            Some(path),
            Box::new(now_ms),
            MODEL_DISCOVERY_FRESH_TTL_MS,
            MODEL_DISCOVERY_STALE_TTL_MS,
            MODEL_DISCOVERY_FAILURE_TTL_MS,
            MODEL_DISCOVERY_TIMEOUT_MS,
            MODEL_DISCOVERY_MAX_ENTRIES,
        )
    });
    &CACHE
}

pub(crate) fn lookup_shared(
    key: &str,
    discover: ModelDiscoveryWork,
    refresh: Option<&str>,
) -> ModelDiscoveryResult {
    shared_cache().lookup(key, discover, refresh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    fn test_cache(
        now: Arc<AtomicI64>,
        fresh_ttl_ms: i64,
        failure_ttl_ms: i64,
    ) -> ProviderModelDiscoveryCache {
        ProviderModelDiscoveryCache::new(
            None,
            Box::new(move || now.load(Ordering::SeqCst)),
            fresh_ttl_ms,
            24 * 60 * 60_000,
            failure_ttl_ms,
            5_000,
            64,
        )
    }

    fn catalog(slug: &str) -> Value {
        json!({
            "models": [{"slug": slug, "name": slug}],
            "source": "test",
            "cached": false,
        })
    }

    #[test]
    fn fresh_catalog_hit_and_manual_refresh_throttle() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let cache = test_cache(now.clone(), 30 * 60_000, 30_000);
        let calls = Arc::new(AtomicUsize::new(0));
        let key =
            r#"["opencode","opencode",null,null,null,null,null,null,null,null,false,null,"/repo"]"#;
        let discover = {
            let calls = calls.clone();
            move || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(catalog("gpt-5"))
            }
        };
        assert_eq!(
            cache.lookup(key, Box::new(discover), None).unwrap()["cached"],
            json!(false)
        );
        now.fetch_add(59_000, Ordering::SeqCst);
        let calls2 = calls.clone();
        assert_eq!(
            cache
                .lookup(
                    key,
                    Box::new(move || {
                        calls2.fetch_add(1, Ordering::SeqCst);
                        Ok(catalog("gpt-6"))
                    }),
                    Some("now"),
                )
                .unwrap()["cached"],
            json!(true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        now.fetch_add(61_000, Ordering::SeqCst);
        let calls3 = calls.clone();
        assert_eq!(
            cache
                .lookup(
                    key,
                    Box::new(move || {
                        calls3.fetch_add(1, Ordering::SeqCst);
                        Ok(catalog("gpt-6"))
                    }),
                    Some("now"),
                )
                .unwrap()
                .get("models")
                .and_then(Value::as_array)
                .unwrap()[0]["slug"],
            json!("gpt-6")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn failure_replay_and_degraded_retains_last_good() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let cache = test_cache(now.clone(), 1_000, 10_000);
        let key = "failure-key";
        assert!(cache
            .lookup(key, Box::new(|| Ok(catalog("good"))), None)
            .is_ok());
        now.fetch_add(5_000, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        let degraded = json!({"models": [], "source": "test", "cached": false, "degraded": true});
        let degraded_clone = degraded.clone();
        let result = cache
            .lookup(key, Box::new(move || Ok(degraded_clone)), Some("now"))
            .unwrap();
        assert_eq!(result["cached"], json!(true));
        assert_eq!(result["models"][0]["slug"], json!("good"));
        let replay = cache
            .lookup(key, Box::new(|| Ok(catalog("unused"))), Some("now"))
            .unwrap();
        assert_eq!(replay["cached"], json!(true));
        assert_eq!(cache.size(), 1);
    }

    #[test]
    fn concurrent_lookup_single_flights() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let cache = Arc::new(test_cache(now, 30 * 60_000, 30_000));
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let cache = cache.clone();
            let calls = calls.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                cache.lookup(
                    "singleflight-key",
                    Box::new(move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(80));
                        Ok(catalog("shared"))
                    }),
                    None,
                )
            }));
        }
        for thread in threads {
            assert!(thread.join().unwrap().is_ok());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn timeout_replays_briefly_without_respawning() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let clock = now.clone();
        let cache = ProviderModelDiscoveryCache::new(
            None,
            Box::new(move || clock.load(Ordering::SeqCst)),
            30 * 60_000,
            24 * 60 * 60_000,
            500,
            30,
            64,
        );
        let key = "timeout-key";
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_first = calls.clone();
        let result = cache.lookup(
            key,
            Box::new(move || {
                calls_first.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(150));
                Ok(catalog("late"))
            }),
            None,
        );
        assert!(result.unwrap_err().contains("timed out"));
        let calls_second = calls.clone();
        let replay = cache.lookup(
            key,
            Box::new(move || {
                calls_second.fetch_add(1, Ordering::SeqCst);
                Ok(catalog("unused"))
            }),
            None,
        );
        assert!(replay.unwrap_err().contains("timed out"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        now.fetch_add(600, Ordering::SeqCst);
        let recovered = cache
            .lookup(key, Box::new(|| Ok(catalog("recovered"))), None)
            .unwrap();
        assert_eq!(recovered["models"][0]["slug"], json!("recovered"));
    }

    #[test]
    fn empty_authoritative_response_replays_briefly() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let cache = test_cache(now.clone(), 30 * 60_000, 500);
        let key = "empty-key";
        let empty = json!({"models": [], "source": "test", "cached": false});
        let empty_clone = empty.clone();
        assert_eq!(
            cache
                .lookup(key, Box::new(move || Ok(empty_clone)), None)
                .unwrap()["models"],
            json!([])
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let replay = cache
            .lookup(
                key,
                Box::new(move || {
                    calls_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(catalog("unused"))
                }),
                None,
            )
            .unwrap();
        assert_eq!(replay["models"], json!([]));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(cache.size(), 0);
        now.fetch_add(600, Ordering::SeqCst);
        let recovered = cache
            .lookup(key, Box::new(|| Ok(catalog("recovered"))), None)
            .unwrap();
        assert_eq!(recovered["models"][0]["slug"], json!("recovered"));
    }

    #[test]
    fn persisted_catalog_hydrates_and_rewrites_versioned_snapshot() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let dir = std::env::temp_dir().join(format!(
            "synara-model-cache-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let path = dir.join("provider-models").join("catalogs.json");
        let clock = now.clone();
        {
            let cache = ProviderModelDiscoveryCache::new(
                Some(path.clone()),
                Box::new(move || clock.load(Ordering::SeqCst)),
                30 * 60_000,
                24 * 60 * 60_000,
                30_000,
                5_000,
                64,
            );
            assert!(cache
                .lookup("persist-key", Box::new(|| Ok(catalog("persisted"))), None)
                .is_ok());
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let document: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(document["version"], json!(2));
        assert_eq!(document["entries"][0]["key"], json!("persist-key"));
        now.fetch_add(60_000, Ordering::SeqCst);
        let clock = now.clone();
        let hydrated = ProviderModelDiscoveryCache::new(
            Some(path.clone()),
            Box::new(move || clock.load(Ordering::SeqCst)),
            30 * 60_000,
            24 * 60 * 60_000,
            30_000,
            5_000,
            64,
        );
        let result = hydrated
            .lookup(
                "persist-key",
                Box::new(|| Err("must not rediscover".to_string())),
                None,
            )
            .unwrap();
        assert_eq!(result["cached"], json!(true));
        assert_eq!(result["models"][0]["slug"], json!("persisted"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_catalog_revalidates_in_background() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let cache = test_cache(now.clone(), 1_000, 30_000);
        let key = "stale-key";
        assert!(cache
            .lookup(key, Box::new(|| Ok(catalog("old"))), None)
            .is_ok());
        now.fetch_add(5_000, Ordering::SeqCst);
        let result = cache
            .lookup(
                key,
                Box::new(|| {
                    std::thread::sleep(Duration::from_millis(100));
                    Ok(catalog("new"))
                }),
                None,
            )
            .unwrap();
        assert_eq!(result["cached"], json!(true));
        assert_eq!(result["models"][0]["slug"], json!("old"));
        std::thread::sleep(Duration::from_millis(180));
        let refreshed = cache
            .lookup(key, Box::new(|| Ok(catalog("unused"))), Some("now"))
            .unwrap();
        assert_eq!(refreshed["models"][0]["slug"], json!("new"));
    }
}
