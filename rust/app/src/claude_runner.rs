//! Claude provider runtime: drives the official `claude` CLI through its
//! bidirectional stream-json control protocol. Authentication never passes
//! through Synara: only the official binary reads OAuth credentials, so
//! tokens/cookies are never extracted or replayed outside it.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use rusqlite::params;
use serde_json::{Value, json};

use crate::acp_runner::{
    append_activity, append_assistant_text, approval_request_kind_from_type,
    approval_requested_summary, err, redact_sensitive_json_fields,
    requested_mcp_tool_call_presentation, session_set_event, set_session, set_turn_state,
    truncate_activity_detail,
};
use crate::orchestration_engine::{open_state_rw, uuid_v4};
use crate::todo::{WsErr, iso_now_ms};

#[derive(Clone)]
pub(crate) struct ClaudeLiveCommands {
    pub commands: Vec<Value>,
    pub init_tool_names: Option<Vec<String>>,
    pub artifacts_enabled: bool,
}

struct ClaudeSessionDiscovery {
    commands: Vec<Value>,
    agents: Option<Vec<Value>>,
    init_tool_names: Option<Vec<String>>,
    artifacts_enabled: bool,
    command_discovery_key: String,
    account_discovery_key: String,
}

type SharedClaudeSessionDiscovery = Arc<Mutex<ClaudeSessionDiscovery>>;

#[derive(Clone, PartialEq, Eq)]
struct ClaudeFlagState {
    always_thinking_enabled: Option<bool>,
    effort: Option<String>,
    ultracode: bool,
    fast_mode: bool,
}

struct RunningTurn {
    stdin: Arc<Mutex<ChildStdin>>,
    cancelled: Arc<AtomicBool>,
    /// Command uuids of steers the CLI has not started reading yet, ported
    /// from upstream `pendingSteers`: while one is pending, foreground work
    /// is moved to the background so the CLI reaches the model request that
    /// reads the steer instead of holding it for minutes.
    pending_steers: Arc<Mutex<std::collections::HashSet<String>>>,
    discovery: SharedClaudeSessionDiscovery,
}

static RUNNING: LazyLock<Mutex<HashMap<String, RunningTurn>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Cancellation requested while a turn is still starting (spawning and
/// initializing the CLI) must be retained until the turn can honor it instead
/// of being dropped because no `RunningTurn` exists yet.
static STARTING_CANCEL: LazyLock<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct StartingCancelRegistration {
    thread_id: String,
    cancelled: Arc<AtomicBool>,
}

impl Drop for StartingCancelRegistration {
    fn drop(&mut self) {
        if let Ok(mut map) = STARTING_CANCEL.lock() {
            let still_current = map
                .get(&self.thread_id)
                .is_some_and(|current| Arc::ptr_eq(current, &self.cancelled));
            if still_current {
                map.remove(&self.thread_id);
            }
        }
    }
}

fn begin_starting_turn_cancellation(
    thread_id: &str,
) -> (Arc<AtomicBool>, StartingCancelRegistration) {
    let cancelled = Arc::new(AtomicBool::new(false));
    if let Ok(mut map) = STARTING_CANCEL.lock() {
        map.insert(thread_id.to_string(), cancelled.clone());
    }
    (
        cancelled.clone(),
        StartingCancelRegistration {
            thread_id: thread_id.to_string(),
            cancelled,
        },
    )
}

/// Newline-delimited JSON frames from the CLI stdout. A dedicated reader
/// thread decouples blocking pipe reads from the turn loop so control
/// requests can observe the SDK's bounded response timeout without wedging
/// turn completion. Control responses are correlated by `request_id` and
/// queued frames preserve ordinary stream messages for the main loop.
struct ClaudeStdout {
    frames: Receiver<Value>,
    pending: Arc<Mutex<ControlPending>>,
}

struct ControlPending {
    waiters: HashMap<String, Sender<Value>>,
    closed: bool,
}

impl ClaudeStdout {
    fn from_child(stdout: ChildStdout) -> Self {
        let (frame_tx, frames) = mpsc::channel::<Value>();
        let pending = Arc::new(Mutex::new(ControlPending {
            waiters: HashMap::new(),
            closed: false,
        }));
        let reader_pending = pending.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if value.get("type").and_then(Value::as_str) == Some("control_response") {
                    if let Some(request_id) = value
                        .pointer("/response/request_id")
                        .and_then(Value::as_str)
                    {
                        let waiter = reader_pending.lock().ok().and_then(|mut pending| {
                            pending.waiters.remove(request_id)
                        });
                        if let Some(waiter) = waiter {
                            let _ = waiter.send(value);
                            continue;
                        }
                    }
                }
                if frame_tx.send(value).is_err() {
                    break;
                }
            }
            if let Ok(mut pending) = reader_pending.lock() {
                pending.closed = true;
                pending.waiters.clear();
            }
        });
        Self { frames, pending }
    }

    fn recv_blocking(&self) -> Option<Value> {
        self.frames.recv().ok()
    }
}

const CLAUDE_CONTEXT_USAGE_TIMEOUT: Duration = Duration::from_millis(1_000);

#[derive(Clone)]
struct ClaudeContextUsageState {
    control_enabled: bool,
    last_known_context_window: Option<f64>,
    last_known_auto_compact_threshold: Option<f64>,
    emitted_context_usage_warnings: HashSet<String>,
}

impl ClaudeContextUsageState {
    fn initial(selected_model: Option<&str>, selected_settings: &Value) -> Self {
        Self {
            control_enabled: true,
            last_known_context_window: resolve_claude_model_context_window(selected_model),
            last_known_auto_compact_threshold: positive_json_number(
                selected_settings.get("autoCompactWindow"),
            ),
            emitted_context_usage_warnings: HashSet::new(),
        }
    }

    fn reset_for_model(&mut self, selected_model: Option<&str>, selected_settings: &Value) {
        self.last_known_context_window = resolve_claude_model_context_window(selected_model);
        self.last_known_auto_compact_threshold =
            positive_json_number(selected_settings.get("autoCompactWindow"));
        self.emitted_context_usage_warnings.remove("near-window");
        self.emitted_context_usage_warnings.remove("large-prompt");
    }

    fn observe_live_context_usage(&mut self, usage: &Value) {
        if let Some(raw) = positive_json_number(usage.get("rawMaxTokens")) {
            self.last_known_context_window = Some(raw);
        }
        if let Some(threshold) = positive_json_number(usage.get("autoCompactThreshold")) {
            self.last_known_auto_compact_threshold = Some(threshold);
        }
    }

    fn observe_result_context_window(&mut self, model_usage: Option<&Value>) {
        let reported = max_context_window_from_model_usage(model_usage);
        if let Some(window) =
            resolve_effective_claude_context_window(reported, self.last_known_context_window)
        {
            self.last_known_context_window = Some(window);
        }
    }

    fn effective_budget(&self, selected_settings: &Value, selected_model: Option<&str>) -> f64 {
        let capacity = self
            .last_known_context_window
            .or_else(|| claude_model_suffix_context_window(selected_model));
        let auto_budget = self.last_known_auto_compact_threshold.or_else(|| {
            positive_json_number(selected_settings.get("autoCompactWindow"))
        });
        match (auto_budget, capacity) {
            (Some(budget), Some(capacity)) => budget.min(capacity),
            (Some(budget), None) => budget,
            (None, Some(capacity)) => capacity,
            (None, None) => 200_000.0,
        }
    }
}

/// Port of upstream `ClaudeRequestUsage`: counts request snapshots within a
/// Claude turn so repeated delivery of the same API response is not counted
/// twice, while later output increases for that response still are. The
/// previous settled turn is retained so its already-settled tail stays ignored.
#[derive(Clone, Default)]
struct ClaudeRequestUsage {
    requests: HashMap<String, f64>,
    previous_requests: HashMap<String, f64>,
    cache_reads: HashMap<String, f64>,
}

impl ClaudeRequestUsage {
    fn settle_turn(&mut self) {
        self.cache_reads.clear();
        if self.requests.is_empty() {
            return;
        }
        self.previous_requests = std::mem::take(&mut self.requests);
    }

    fn add(&mut self, message_id: &str, tokens: f64, cache_read_tokens: f64) -> f64 {
        if self.previous_requests.contains_key(message_id) {
            return 0.0;
        }
        let previous = self.requests.get(message_id).copied().unwrap_or(0.0);
        if tokens <= previous {
            return 0.0;
        }
        self.requests.insert(message_id.to_string(), tokens);
        let existing_cache = self.cache_reads.get(message_id).copied().unwrap_or(0.0);
        self.cache_reads.insert(
            message_id.to_string(),
            tokens.min(existing_cache.max(cache_read_tokens)),
        );
        tokens - previous
    }

    fn unsettled_cache_read_tokens(&self) -> f64 {
        self.cache_reads.values().sum()
    }

    fn reset(&mut self) {
        self.requests.clear();
        self.previous_requests.clear();
        self.cache_reads.clear();
    }
}

/// The preceding native result's cumulative query-pipeline counters, retained
/// so a long-lived Claude process reports per-turn differences (upstream
/// `ClaudeResultUsageBaseline`).
#[derive(Clone)]
struct ClaudeResultUsageBaseline {
    model_usage: Option<Value>,
    total_cost_usd: Option<f64>,
}

/// One turn's delta against the preceding native result (upstream
/// `claudeTurnResultUsage`).
struct ClaudeTurnResultUsage {
    model_usage: Value,
    total_cost_usd: Option<Value>,
}

fn claude_result_usage_baseline(result: &Value) -> ClaudeResultUsageBaseline {
    ClaudeResultUsageBaseline {
        model_usage: result
            .get("modelUsage")
            .filter(|value| value.is_object())
            .cloned(),
        total_cost_usd: result
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite()),
    }
}

/// Upstream `delta`: a counter drop is a reset and contributes its full value.
fn claude_result_usage_delta(current: Option<&Value>, before: Option<&Value>) -> Option<Value> {
    let current = current?;
    if let Some(current_number) = current.as_f64().filter(|value| value.is_finite()) {
        let delta = match before.and_then(Value::as_f64).filter(|value| value.is_finite()) {
            Some(before_number) if current_number >= before_number => {
                current_number - before_number
            }
            _ => current_number,
        };
        return Some(json_token_number(delta));
    }
    Some(current.clone())
}

fn claude_model_usage_delta(current: &Value, before: Option<&Value>) -> Value {
    let mut entry = current.as_object().cloned().unwrap_or_default();
    let before = before.and_then(Value::as_object);
    for key in [
        "inputTokens",
        "outputTokens",
        "cacheReadInputTokens",
        "cacheCreationInputTokens",
        "webSearchRequests",
        "costUSD",
    ] {
        match claude_result_usage_delta(entry.get(key), before.and_then(|usage| usage.get(key))) {
            Some(value) => {
                entry.insert(key.to_string(), value);
            }
            None => {
                entry.remove(key);
            }
        }
    }
    if let Some(thinking) = entry.get("thinkingTokens").cloned() {
        match claude_result_usage_delta(
            Some(&thinking),
            before.and_then(|usage| usage.get("thinkingTokens")),
        ) {
            Some(value) => {
                entry.insert("thinkingTokens".to_string(), value);
            }
            None => {
                entry.remove("thinkingTokens");
            }
        }
    }
    Value::Object(entry)
}

fn claude_turn_result_usage(
    result: &Value,
    previous: Option<&ClaudeResultUsageBaseline>,
) -> ClaudeTurnResultUsage {
    let mut model_usage = serde_json::Map::new();
    if let Some(entries) = result.get("modelUsage").and_then(Value::as_object) {
        for (model, current) in entries {
            let before = previous
                .and_then(|baseline| baseline.model_usage.as_ref())
                .and_then(|usage| usage.get(model));
            model_usage.insert(model.clone(), claude_model_usage_delta(current, before));
        }
    }
    let total_cost_usd = result
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|current| match previous.and_then(|baseline| baseline.total_cost_usd) {
            Some(before) if current >= before => json_token_number(current - before),
            _ => json_token_number(current),
        });
    ClaudeTurnResultUsage {
        model_usage: Value::Object(model_usage),
        total_cost_usd,
    }
}

/// Cumulative processed-token accounting carried by a live Claude session,
/// ported from upstream `ClaudeSessionContext` (`processedTokenTotal`,
/// `processedTokenTurnBaseline`, `processedTokenResultBaseline`,
/// `processedTokenBaselineKnown`) plus the process-scoped result usage baseline
/// and native session identity used to scope result deltas.
#[derive(Clone)]
struct ClaudeTokenAccounting {
    processed_token_total: f64,
    processed_token_turn_baseline: f64,
    processed_token_result_baseline: f64,
    baseline_known: bool,
    request_usage: ClaudeRequestUsage,
    result_usage_baseline: Option<ClaudeResultUsageBaseline>,
    result_usage_may_include_resumed_totals: bool,
    last_thread_started_id: Option<String>,
}

impl Default for ClaudeTokenAccounting {
    fn default() -> Self {
        Self {
            processed_token_total: 0.0,
            processed_token_turn_baseline: 0.0,
            processed_token_result_baseline: 0.0,
            baseline_known: true,
            request_usage: ClaudeRequestUsage::default(),
            result_usage_baseline: None,
            result_usage_may_include_resumed_totals: false,
            last_thread_started_id: None,
        }
    }
}

struct ClaudeResultSettlement {
    total_processed_tokens: Option<f64>,
    main_loop_tokens: f64,
    main_loop_cache_read_tokens: f64,
}

impl ClaudeTokenAccounting {
    fn begin_turn(&mut self) {
        self.processed_token_turn_baseline = self.processed_token_total;
    }

    fn mark_resumed_process(&mut self) {
        self.result_usage_may_include_resumed_totals = true;
    }

    /// Upstream `ensureThreadId`: a native session identity change starts a
    /// fresh result-usage baseline. Once a result settles, a later identity
    /// change counts fresh usage rather than withholding another result.
    fn observe_session_identity(&mut self, session_id: &str) {
        if session_id.is_empty() || self.last_thread_started_id.as_deref() == Some(session_id) {
            return;
        }
        self.result_usage_baseline = None;
        self.last_thread_started_id = Some(session_id.to_string());
    }

    /// Compute this result's per-turn model/cost delta and advance the baseline.
    /// The first result of a resumed process may carry restored session totals,
    /// so it only becomes the baseline and returns no attributable usage.
    fn observe_result_usage(&mut self, result: &Value) -> Option<ClaudeTurnResultUsage> {
        let unattributable = self.result_usage_baseline.is_none()
            && self.result_usage_may_include_resumed_totals;
        let usage = if unattributable {
            None
        } else {
            Some(claude_turn_result_usage(
                result,
                self.result_usage_baseline.as_ref(),
            ))
        };
        self.result_usage_baseline = Some(claude_result_usage_baseline(result));
        self.result_usage_may_include_resumed_totals = false;
        usage
    }

    /// Add one assistant request snapshot and return the newly observed delta.
    fn record_request_usage(
        &mut self,
        message_id: Option<&str>,
        tokens: Option<f64>,
        cache_read_tokens: f64,
    ) -> f64 {
        let Some(message_id) = message_id else {
            return 0.0;
        };
        let Some(tokens) = tokens else {
            return 0.0;
        };
        let added = self
            .request_usage
            .add(message_id, tokens, cache_read_tokens);
        self.processed_token_total += added;
        added
    }

    /// Fold a failed result leg that is retried in place (edge block or login
    /// refresh). The token total stays monotonic and the leg is carried into
    /// the turn's eventual settlement instead of advancing the result baseline.
    fn fold_retried_leg(
        &mut self,
        leg: &ClaudeResultLeg,
        retried_processed_tokens: &mut f64,
        retried_cache_read_tokens: &mut f64,
    ) {
        self.processed_token_total = self.processed_token_total.max(
            self.processed_token_result_baseline
                + *retried_processed_tokens
                + leg.processed_tokens.unwrap_or(0.0),
        );
        *retried_processed_tokens =
            (self.processed_token_total - self.processed_token_result_baseline).max(0.0);
        *retried_cache_read_tokens += leg.cache_read_tokens.unwrap_or(0.0);
    }

    /// Reconcile a settled result leg into the cumulative total and report the
    /// turn's main-loop accounting. A completed result may correct the estimate
    /// down; failed/interrupted results retain the higher observed estimate.
    /// Advances the result baseline and settles this turn's request counters.
    fn settle_result_metrics(
        &mut self,
        completed: bool,
        result_present: bool,
        result_carried: bool,
        leg: &ClaudeResultLeg,
        retried_processed_tokens: f64,
        retried_cache_read_tokens: f64,
    ) -> ClaudeResultSettlement {
        if !result_carried {
            if let Some(result_processed) = leg.processed_tokens {
                let reconciled = self.processed_token_result_baseline
                    + retried_processed_tokens
                    + result_processed;
                self.processed_token_total = if completed {
                    reconciled
                } else {
                    self.processed_token_total.max(reconciled)
                };
            }
        }
        let total_processed_tokens = if self.processed_token_total > 0.0 {
            Some(self.processed_token_total)
        } else {
            leg.processed_tokens
        };
        let baseline = if result_present {
            self.processed_token_result_baseline
        } else {
            self.processed_token_turn_baseline
        };
        let main_loop_tokens = (self.processed_token_total - baseline).max(0.0);
        let cache_read_tokens =
            if completed && result_present && leg.cache_read_tokens.is_some() {
                leg.cache_read_tokens.unwrap_or(0.0) + retried_cache_read_tokens
            } else {
                self.request_usage.unsettled_cache_read_tokens()
            };
        let main_loop_cache_read_tokens = main_loop_tokens.min(cache_read_tokens);
        self.processed_token_result_baseline = self.processed_token_total;
        self.request_usage.settle_turn();
        ClaudeResultSettlement {
            total_processed_tokens,
            main_loop_tokens,
            main_loop_cache_read_tokens,
        }
    }

    fn settle_result(
        &mut self,
        completed: bool,
        leg: &ClaudeResultLeg,
        retried_processed_tokens: f64,
    ) -> Option<f64> {
        self.settle_result_metrics(
            completed,
            true,
            false,
            leg,
            retried_processed_tokens,
            0.0,
        )
        .total_processed_tokens
    }

    /// Port of upstream `conversation_reset`: the live query survives `/clear`
    /// while the SDK conversation counters restart. Request tracking and the
    /// result usage baseline clear so repeated response identities and streaming
    /// counters count fresh, and both processed baselines advance to the
    /// retained cumulative total.
    fn reset_conversation(&mut self) {
        self.request_usage.reset();
        self.result_usage_baseline = None;
        self.result_usage_may_include_resumed_totals = false;
        self.processed_token_turn_baseline = self.processed_token_total;
        self.processed_token_result_baseline = self.processed_token_total;
    }
}

/// `turn.completed` accounting payload for a Claude turn, ported from upstream
/// `completeTurn`'s projected fields.
fn claude_turn_completed_accounting(
    accounting: &mut ClaudeTokenAccounting,
    result: Option<&Value>,
    main_loop_tokens: f64,
    main_loop_cache_read_tokens: f64,
) -> Value {
    let mut payload = serde_json::Map::new();
    payload.insert("tokenAccountingVersion".to_string(), json!(1));
    payload.insert(
        "mainLoopTokens".to_string(),
        json_token_number(main_loop_tokens),
    );
    payload.insert(
        "mainLoopCacheReadTokens".to_string(),
        json_token_number(main_loop_cache_read_tokens),
    );
    payload.insert(
        "claudeResultObserved".to_string(),
        json!(result.is_some()),
    );
    if let Some(result) = result {
        if let Some(stop_reason) = result.get("stop_reason").filter(|value| !value.is_null()) {
            payload.insert("stopReason".to_string(), stop_reason.clone());
        }
        if let Some(usage) = result
            .get("usage")
            .filter(|value| value.is_object())
        {
            payload.insert("usage".to_string(), usage.clone());
        }
        if let Some(turn_usage) = accounting.observe_result_usage(result) {
            payload.insert("modelUsage".to_string(), turn_usage.model_usage);
            if let Some(total_cost_usd) = turn_usage.total_cost_usd {
                payload.insert("totalCostUsd".to_string(), total_cost_usd);
            }
        }
    }
    Value::Object(payload)
}

/// Assistant-frame error diagnostics captured for the active turn, ported
/// from upstream `ClaudeTurnState.assistantError`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ClaudeAssistantError {
    code: String,
    message: String,
    http_status: Option<u16>,
}

fn is_js_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Upstream `claudeApiErrorStatus`: Claude Code prefixes API failures with
/// "API Error: <status>"; keep only the first well-formed status.
fn claude_api_error_status(text: &str) -> Option<u16> {
    const NEEDLE: &str = "API Error: ";
    let bytes = text.as_bytes();
    let mut search_from = 0usize;
    while let Some(offset) = text[search_from..].find(NEEDLE) {
        let position = search_from + offset;
        search_from = position + 1;
        let preceding_ok = position == 0 || !is_js_word_byte(bytes[position - 1]);
        let digits_start = position + NEEDLE.len();
        if !preceding_ok || digits_start + 3 > bytes.len() {
            continue;
        }
        let d0 = bytes[digits_start];
        let d1 = bytes[digits_start + 1];
        let d2 = bytes[digits_start + 2];
        if !(d0.is_ascii_digit() && d1.is_ascii_digit() && d2.is_ascii_digit()) {
            continue;
        }
        let following_ok =
            digits_start + 3 == bytes.len() || !is_js_word_byte(bytes[digits_start + 3]);
        if !following_ok {
            continue;
        }
        let status =
            (d0 - b'0') as u16 * 100 + (d1 - b'0') as u16 * 10 + (d2 - b'0') as u16;
        return (100..=599).contains(&status).then_some(status);
    }
    None
}

fn claude_assistant_error_message(error: &str) -> &'static str {
    match error {
        "authentication_failed" => {
            "Claude is not authenticated. Run `claude auth login --claudeai`, then retry."
        }
        "oauth_org_not_allowed" => {
            "Claude authentication succeeded, but this organization does not allow Claude Code."
        }
        "account_on_hold" => {
            "The active Claude account is on hold. Resolve the account issue, then retry."
        }
        "verification_required" => {
            "Claude requires organization verification for this account. Complete it, then retry."
        }
        "billing_error" => {
            "Claude billing or subscription access failed. Check the active Claude account, then retry."
        }
        "rate_limit" => "Claude rate limit reached. Wait briefly, then retry.",
        "overloaded" => "Claude is temporarily overloaded. Retry in a moment.",
        "invalid_request" => "Claude rejected the request as invalid.",
        "model_not_found" => "The selected Claude model is unavailable for this account.",
        "server_error" => "Claude returned a server error. Retry in a moment.",
        "max_output_tokens" => {
            "Claude reached the maximum output length before completing the turn."
        }
        "unknown" => "Claude failed to complete the turn.",
        "cloud_credential_error" => {
            "Claude could not use the cloud provider credentials. Check or refresh them, then retry."
        }
        _ => "Claude failed to complete the turn.",
    }
}

/// Upstream `claudeAssistantErrorRequiresProcessRestart`: Claude Code caches
/// account credentials in the live SDK process, so these failures cannot
/// recover by reusing that query after the user logs in or resolves the
/// account issue. Edge blocks and other non-auth failures keep the session.
fn claude_assistant_error_requires_process_restart(code: &str) -> bool {
    matches!(
        code,
        "authentication_failed"
            | "oauth_org_not_allowed"
            | "account_on_hold"
            | "verification_required"
            | "billing_error"
            | "cloud_credential_error"
    )
}

fn claude_edge_blocked_message(retries: usize) -> String {
    let retried = if retries > 0 {
        format!(
            ", still blocked after {retries} automatic {}",
            if retries == 1 { "retry" } else { "retries" }
        )
    } else {
        String::new()
    };
    format!(
        "Anthropic's Cloudflare edge temporarily blocked the request (HTTP 403){retried}. Your Claude login is fine; send a message to continue."
    )
}

/// Port of upstream `CLAUDE_AUTH_REFRESH_TIMEOUT_MS`: bounds the refresh
/// before the turn is re-prompted; a slow refresh then fails like before.
const CLAUDE_AUTH_REFRESH_TIMEOUT_MS: u64 = 30_000;

/// Port of upstream `CLAUDE_AUTH_REFRESH_CONTINUATION_PROMPT`. Sent as a
/// synthetic prompt because Claude Code drops its API-error message from the
/// model's history, so the conversation resumes after the last real exchange.
const CLAUDE_AUTH_REFRESH_CONTINUATION_PROMPT: &str = "Your previous request failed because the Claude login token had expired before a response arrived. The login has been refreshed. Continue the task from where you left off.";

/// Port of upstream `CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS`: a direct credential
/// takes precedence over the stored login and cannot be refreshed by
/// `claude auth status`, so a retry would fail the same way.
const CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// Upstream `isClaudeExpiredLoginError`: only an HTTP 401
/// `authentication_failed` is an expired login. A Cloudflare edge block (403)
/// and a missing login (no API call) are not expiries.
fn is_claude_expired_login_error(error: &str, http_status: Option<u16>) -> bool {
    error == "authentication_failed" && http_status == Some(401)
}

/// Upstream `claudeLoginIsRefreshable`: a stored login can be renewed unless
/// the launch environment carries a direct credential override.
fn claude_login_is_refreshable(environment: &[(String, String)]) -> bool {
    CLAUDE_DIRECT_CREDENTIAL_ENV_KEYS.iter().all(|key| {
        environment_value(environment, key)
            .map(str::trim)
            .is_none_or(str::is_empty)
    })
}

/// Upstream `canRetryExpiredLogin`: an expired login this turn can refresh
/// and has not yet retried.
fn can_retry_expired_login(
    assistant_error: Option<&ClaudeAssistantError>,
    auth_refresh_retried: bool,
    login_refreshable: bool,
) -> bool {
    !auth_refresh_retried
        && login_refreshable
        && assistant_error
            .is_some_and(|error| is_claude_expired_login_error(&error.code, error.http_status))
}

enum ClaudeAuthRefreshFailure {
    TimedOut,
    Failed(String),
}

/// Port of upstream `nudgeClaudeTokenRefresh`: ask the official CLI to
/// validate and rotate its stored login via `claude auth status`. The refresh
/// is serialized with every other auth-status probe (the refresh token is
/// single-use), bounded at the upstream 30s timeout, and honours turn
/// cancellation. Failure is non-fatal: another process may have refreshed the
/// token meanwhile, so the turn still retries once.
fn nudge_claude_token_refresh(
    binary_path: &str,
    account_plan: &ClaudeAccountPlan,
    enable_artifacts: Option<bool>,
    cancelled: &Arc<AtomicBool>,
) -> Result<(), ClaudeAuthRefreshFailure> {
    let deadline =
        std::time::Instant::now() + Duration::from_millis(CLAUDE_AUTH_REFRESH_TIMEOUT_MS);
    let Some(_guard) =
        crate::provider_cache::acquire_claude_auth_status_lock_until(deadline, cancelled)
    else {
        return Err(ClaudeAuthRefreshFailure::TimedOut);
    };
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(ClaudeAuthRefreshFailure::TimedOut);
    }
    let mut command = claude_process_command(binary_path, account_plan, None, enable_artifacts);
    command
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let result = crate::process_command::run_command_capture_with_timeout_output_and_cancellation(
        command,
        remaining,
        None,
        crate::process_command::CliCommandOptions::default(),
        None,
        Some(cancelled.clone()),
    );
    match result {
        Ok(output) if output.timed_out => Err(ClaudeAuthRefreshFailure::TimedOut),
        Ok(output) if output.code != 0 => Err(ClaudeAuthRefreshFailure::Failed(format!(
            "claude auth status exited with code {}",
            output.code
        ))),
        Ok(_) => Ok(()),
        Err(error) => Err(ClaudeAuthRefreshFailure::Failed(
            error.message().to_string(),
        )),
    }
}

fn sanitize_claude_display_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).collect();
    let filtered: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| {
            let normalized = line.trim().to_lowercase();
            !(normalized.starts_with("[ede_diagnostic]")
                && normalized.contains("result_type=")
                && normalized.contains("stop_reason="))
        })
        .collect();
    if filtered.is_empty()
        && lines
            .iter()
            .any(|line| line.trim().to_lowercase().starts_with("[ede_diagnostic]"))
    {
        return String::new();
    }
    filtered.join("\n")
}

fn extract_claude_text_content(value: &Value) -> String {
    match value {
        Value::String(text) => sanitize_claude_display_text(text),
        Value::Array(entries) => entries
            .iter()
            .map(extract_claude_text_content)
            .collect::<Vec<_>>()
            .join(""),
        Value::Object(object) => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                sanitize_claude_display_text(text)
            } else if let Some(content) = object.get("content") {
                extract_claude_text_content(content)
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

fn claude_assistant_error(
    error: &str,
    message_text: &str,
    edge_block_retries: usize,
) -> ClaudeAssistantError {
    let edge_blocked = error == "authentication_failed" && is_edge_blocked_text(message_text);
    let http_status = if edge_blocked {
        Some(403)
    } else {
        claude_api_error_status(message_text)
    };
    if edge_blocked {
        ClaudeAssistantError {
            code: "edge_blocked".to_string(),
            message: claude_edge_blocked_message(edge_block_retries),
            http_status: Some(403),
        }
    } else {
        ClaudeAssistantError {
            code: error.to_string(),
            message: claude_assistant_error_message(error).to_string(),
            http_status,
        }
    }
}

fn claude_assistant_error_from_frame(
    frame: &Value,
    edge_block_retries: usize,
) -> Option<ClaudeAssistantError> {
    let error = frame
        .get("error")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?;
    let message_text = frame
        .pointer("/message/content")
        .map(extract_claude_text_content)
        .unwrap_or_default();
    Some(claude_assistant_error(
        error,
        &message_text,
        edge_block_retries,
    ))
}

fn claude_truncate_activity_detail(value: &str, limit: usize) -> String {
    if value.encode_utf16().count() <= limit {
        return value.to_string();
    }
    let units: Vec<u16> = value.encode_utf16().collect();
    let mut end = limit.saturating_sub(3);
    if end > 0 && (0xD800..=0xDBFF).contains(&units[end - 1]) {
        end -= 1;
    }
    format!("{}...", String::from_utf16_lossy(&units[..end]))
}

fn sanitize_user_facing_error_message(message: &str, fallback: &str) -> String {
    static FILE_URL_STACK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\s+at file://.*$").expect("valid file url stack regex")
    });
    static CALL_STACK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\s+at (?:async )?\S+ \((?:file://|/|[A-Za-z]:\\).*:\d+(?::\d+)?\)$")
            .expect("valid call stack regex")
    });
    let first_line = message.trim().split('\n').next().unwrap_or("").trim();
    let without_file_url = FILE_URL_STACK.replace(first_line, "");
    let sanitized = CALL_STACK
        .replace(&without_file_url, "")
        .trim()
        .to_string();
    if sanitized.is_empty() {
        fallback.to_string()
    } else {
        sanitized
    }
}

fn claude_error_message_is_punctuation_only(text: &str) -> bool {
    !text.is_empty()
        && text.chars().all(|ch| {
            matches!(
                ch,
                ']' | '}' | ')' | '"' | '\'' | '`' | '.' | ',' | ';' | ':' | '!' | '?' | '_' | '-'
            )
        })
}

fn normalize_claude_user_visible_error_message(
    text: Option<&str>,
    status: &str,
) -> Option<String> {
    let text = text?;
    let sanitized = sanitize_claude_display_text(text).trim().to_string();
    if sanitized.is_empty() {
        return None;
    }
    if sanitized == "User interrupted response." {
        return if status == "interrupted" {
            Some("Claude runtime interrupted.".to_string())
        } else {
            None
        };
    }
    if claude_error_message_is_punctuation_only(&sanitized) {
        return Some(
            if status == "interrupted" {
                "Claude runtime interrupted."
            } else {
                "Claude turn failed."
            }
            .to_string(),
        );
    }
    Some(sanitized)
}

fn claude_result_errors_text(frame: &Value) -> String {
    let Some(errors) = frame.get("errors").and_then(Value::as_array) else {
        return String::new();
    };
    errors
        .iter()
        .map(|entry| match entry {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            Value::Bool(value) => value.to_string(),
            Value::Number(value) => value.to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_interrupted_claude_result(frame: &Value) -> bool {
    let errors = claude_result_errors_text(frame);
    if errors.contains("interrupt") {
        return true;
    }
    frame.get("subtype").and_then(Value::as_str) == Some("error_during_execution")
        && frame.get("is_error").and_then(Value::as_bool) == Some(false)
        && (errors.contains("request was aborted")
            || errors.contains("interrupted by user")
            || errors.contains("aborted"))
}

fn claude_result_turn_status(frame: &Value) -> &'static str {
    let subtype = frame.get("subtype").and_then(Value::as_str).unwrap_or("");
    if subtype == "success" {
        return if frame.get("is_error").and_then(Value::as_bool) == Some(true) {
            "failed"
        } else {
            "completed"
        };
    }
    if is_interrupted_claude_result(frame) {
        return "interrupted";
    }
    if claude_result_errors_text(frame).contains("cancel") {
        return "cancelled";
    }
    "failed"
}

fn claude_terminal_result_status(
    frame: &Value,
    assistant_error: Option<&ClaudeAssistantError>,
    has_pending_interrupt: bool,
) -> &'static str {
    if has_pending_interrupt
        && frame.get("subtype").and_then(Value::as_str) == Some("error_during_execution")
    {
        return "interrupted";
    }
    if assistant_error.is_some() {
        return "failed";
    }
    claude_result_turn_status(frame)
}

fn claude_terminal_error_message(
    assistant_error: Option<&ClaudeAssistantError>,
    result_frame: &Value,
) -> String {
    if let Some(error) = assistant_error {
        return error.message.clone();
    }
    let first_error = result_frame
        .get("errors")
        .and_then(Value::as_array)
        .and_then(|errors| errors.first())
        .and_then(Value::as_str);
    normalize_claude_user_visible_error_message(first_error, "failed")
        .unwrap_or_else(|| "Claude turn failed.".to_string())
}

const QUIET_CLAUDE_SYSTEM_SUBTYPES: &[&str] = &[
    "notification",
    "memory_recall",
    "memory_saved",
    "session_state_changed",
    "worker_shutting_down",
    "elicitation_complete",
    "control_request_progress",
    "plugin_install",
    "turn_duration",
    "agents_killed",
    "permission_retry",
];

fn is_quiet_claude_system_subtype(subtype: &str) -> bool {
    QUIET_CLAUDE_SYSTEM_SUBTYPES.contains(&subtype) || subtype.starts_with("ui_")
}

fn claude_data_warning(subtype: &str) -> Option<&'static str> {
    match subtype {
        "mirror_error" => Some("Claude could not sync part of this session's transcript."),
        "instruction_size_warning" => Some("Some Claude instructions exceeded the size limit."),
        "session_writes_lost" => Some("Claude reported that some session data could not be saved."),
        "file_attachments_missing" => {
            Some("Claude reported that some file attachments are missing.")
        }
        _ => None,
    }
}

/// SDK system subtypes this adapter recognizes, even when the Rust runner does
/// not project them yet. Unknown-subtype diagnostics must stay silent for them
/// so an unported-but-known message never reads like SDK drift.
const KNOWN_CLAUDE_SYSTEM_SUBTYPES: &[&str] = &[
    "init",
    "api_retry",
    "informational",
    "model_refusal_no_fallback",
    "permission_denied",
    "status",
    "compact_boundary",
    "hook_started",
    "hook_progress",
    "hook_response",
    "task_started",
    "task_progress",
    "task_notification",
    "task_updated",
    "files_persisted",
    "background_tasks_changed",
    "commands_changed",
    "model_refusal_fallback",
    "vcs_state_changed",
    "code_change_published",
];

fn is_known_claude_system_subtype(subtype: &str) -> bool {
    KNOWN_CLAUDE_SYSTEM_SUBTYPES.contains(&subtype)
}

/// Upstream `case "informational"`: Claude Code shows `info` lines only in its
/// verbose view, and a Stop hook's "Stop says:" feedback only when it blocked
/// the turn. Everything else is a visible notice.
fn claude_informational_warning(frame: &Value) -> Option<&str> {
    let content = frame.get("content").and_then(Value::as_str)?.trim();
    if content.is_empty() || frame.get("level").and_then(Value::as_str) == Some("info") {
        return None;
    }
    if content.to_ascii_lowercase().starts_with("stop says:")
        && frame.get("prevent_continuation").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    Some(content)
}

/// Upstream `case "model_refusal_no_fallback"`: nothing was retried, so the
/// reply ends here and the refusal text explains why.
fn claude_model_refusal_warning(frame: &Value) -> Option<&str> {
    frame
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|content| !content.is_empty())
}

/// Upstream `case "permission_denied"`: name the denied tool and prefer the
/// automatic reviewer's reason over the terse SDK message.
fn claude_permission_denied_warning(frame: &Value) -> String {
    let reason = frame
        .get("decision_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .or_else(|| {
            frame
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
        })
        .unwrap_or("Claude's automatic permission reviewer denied this action.");
    let tool_name = frame.get("tool_name").and_then(Value::as_str).unwrap_or("");
    format!("{tool_name} was denied: {reason}")
}

fn claude_background_task_is_ambient(task: &Value) -> bool {
    task.get("ambient").and_then(Value::as_bool) == Some(true)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClaudeTaskTarget {
    Root,
    Subagent(String),
}

#[derive(Clone, Debug)]
struct ClaudeSubagentRun {
    tool_use_id: String,
    task_id: Option<String>,
    child_thread_id: String,
    child_message_id: String,
    owner_tool_use_id: Option<String>,
    background: bool,
    title: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ClaudeTaskState {
    runs: HashMap<String, ClaudeSubagentRun>,
    run_history: HashMap<String, ClaudeSubagentRun>,
    tool_owners: HashMap<String, String>,
    task_owners: HashMap<String, String>,
    tool_use_id_by_task_id: HashMap<String, String>,
    tool_use_id_aliases: HashMap<String, String>,
    settled_tool_use_ids: HashMap<String, String>,
    foreground_tasks: HashMap<String, Option<String>>,
}

fn claude_resolve_subagent_tool_use_id(state: &ClaudeTaskState, tool_use_id: &str) -> String {
    state
        .tool_use_id_aliases
        .get(tool_use_id)
        .cloned()
        .unwrap_or_else(|| tool_use_id.to_string())
}

fn claude_subagent_launcher_target(
    state: &ClaudeTaskState,
    run: &ClaudeSubagentRun,
) -> ClaudeTaskTarget {
    match run.owner_tool_use_id.as_deref() {
        Some(owner) if state.run_history.contains_key(owner) => {
            ClaudeTaskTarget::Subagent(owner.to_string())
        }
        _ => ClaudeTaskTarget::Root,
    }
}

fn claude_resolve_task_event_owner(
    state: &ClaudeTaskState,
    task_id: &str,
    tool_use_id: Option<&str>,
) -> (ClaudeTaskTarget, Option<ClaudeSubagentRun>) {
    let subagent_tool_use_id = state
        .tool_use_id_by_task_id
        .get(task_id)
        .cloned()
        .or_else(|| tool_use_id.map(|id| claude_resolve_subagent_tool_use_id(state, id)));
    if let Some(tool_id) = subagent_tool_use_id {
        if let Some(run) = state.run_history.get(&tool_id) {
            return (claude_subagent_launcher_target(state, run), Some(run.clone()));
        }
    }
    let owner_tool_use_id = state
        .task_owners
        .get(task_id)
        .cloned()
        .or_else(|| tool_use_id.and_then(|id| state.tool_owners.get(id).cloned()));
    let owner = owner_tool_use_id
        .as_deref()
        .and_then(|id| state.run_history.get(id));
    match owner {
        Some(run) => (ClaudeTaskTarget::Subagent(run.tool_use_id.clone()), None),
        None => (ClaudeTaskTarget::Root, None),
    }
}

fn claude_pending_tools_launched_by_context(
    state: &ClaudeTaskState,
    pending_tools: &HashMap<String, (String, Value)>,
    context: &ClaudeTaskTarget,
    description: &str,
) -> bool {
    pending_tools.iter().any(|(tool_id, (_, input))| {
        let owner = state.tool_owners.get(tool_id);
        let in_context = match context {
            ClaudeTaskTarget::Root => owner.is_none(),
            ClaudeTaskTarget::Subagent(run_id) => owner == Some(run_id),
        };
        if !in_context {
            return false;
        }
        let tool_description = input
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let tool_command = input
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        tool_description == description || tool_command == description
    })
}

fn claude_resolve_background_task_owner(
    state: &ClaudeTaskState,
    pending_tools: &HashMap<String, (String, Value)>,
    task: &Value,
) -> ClaudeTaskTarget {
    let task_id = task.get("task_id").and_then(Value::as_str).unwrap_or("");
    let known = claude_resolve_task_event_owner(state, task_id, None);
    if known.1.is_some() || known.0 != ClaudeTaskTarget::Root {
        return known.0;
    }
    let parent_task_id = task
        .get("parent_task_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !parent_task_id.is_empty() {
        if let Some(parent_tool_use_id) = state.tool_use_id_by_task_id.get(parent_task_id) {
            if let Some(parent_run) = state.run_history.get(parent_tool_use_id) {
                return ClaudeTaskTarget::Subagent(parent_run.tool_use_id.clone());
            }
        }
    }
    let description = task
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if description.is_empty() {
        return ClaudeTaskTarget::Root;
    }
    if claude_pending_tools_launched_by_context(
        state,
        pending_tools,
        &ClaudeTaskTarget::Root,
        description,
    ) {
        return ClaudeTaskTarget::Root;
    }
    for run in state.runs.values() {
        let target = ClaudeTaskTarget::Subagent(run.tool_use_id.clone());
        if claude_pending_tools_launched_by_context(state, pending_tools, &target, description) {
            return target;
        }
    }
    ClaudeTaskTarget::Root
}

fn claude_ensure_subagent_run(
    state: &mut ClaudeTaskState,
    root_thread_id: &str,
    tool_use_id: &str,
    title: Option<&str>,
    launch_input: Option<Value>,
) -> Option<ClaudeSubagentRun> {
    if let Some(existing) = state.runs.get(tool_use_id) {
        return Some(existing.clone());
    }
    if let Some(previous) = state.run_history.get(tool_use_id).cloned() {
        state.run_history.remove(tool_use_id);
        state.run_history.insert(tool_use_id.to_string(), previous.clone());
        state.runs.insert(tool_use_id.to_string(), previous.clone());
        return Some(previous);
    }
    let owner_tool_use_id = state.tool_owners.get(tool_use_id).cloned();
    let title = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .or_else(|| {
            launch_input.as_ref().and_then(|input| {
                input
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
            })
        })
        .unwrap_or("Subagent task");
    let (child_thread_id, child_message_id) =
        crate::subagent_threads::ensure_subagent_thread_titled(root_thread_id, title)?;
    let background = launch_input
        .as_ref()
        .and_then(|input| input.get("run_in_background"))
        .and_then(Value::as_bool)
        == Some(true);
    let run = ClaudeSubagentRun {
        tool_use_id: tool_use_id.to_string(),
        task_id: None,
        child_thread_id,
        child_message_id,
        owner_tool_use_id,
        background,
        title: Some(title.to_string()),
    };
    state
        .runs
        .insert(tool_use_id.to_string(), run.clone());
    state
        .run_history
        .insert(tool_use_id.to_string(), run.clone());
    Some(run)
}

fn claude_update_subagent_run(state: &mut ClaudeTaskState, run: ClaudeSubagentRun) {
    if state.runs.contains_key(&run.tool_use_id) {
        state
            .runs
            .insert(run.tool_use_id.clone(), run.clone());
    }
    state
        .run_history
        .insert(run.tool_use_id.clone(), run);
}

/// One assistant tool-use block observed while streaming, keyed by its
/// content-block index within the current assistant message (upstream
/// `inFlightTools`). Tracking it from `content_block_start` keeps task
/// ownership, command/description matching, subagent launch attribution and
/// the durable tool-item detail working before the complete `assistant`
/// frame arrives.
#[derive(Clone)]
struct ClaudeStreamingToolUse {
    tool_use_id: String,
    tool_name: String,
    item_type: &'static str,
    title: &'static str,
    detail: String,
    input: Value,
    partial_json: String,
    last_emitted_input_fingerprint: Option<String>,
}

type ClaudeStreamingToolKey = (String, i64);

#[derive(Default)]
struct ClaudeStreamedToolDelta {
    parsed: bool,
    todo_payload: Option<Value>,
    item_updated: Option<(ClaudeStreamingToolKey, ClaudeStreamingToolUse)>,
}

fn claude_streaming_parent_key(frame: &Value) -> String {
    frame
        .get("parent_tool_use_id")
        .and_then(Value::as_str)
        .filter(|parent| !parent.is_empty())
        .unwrap_or("")
        .to_string()
}

fn claude_streaming_tool_key(frame: &Value, index: i64) -> ClaudeStreamingToolKey {
    (claude_streaming_parent_key(frame), index)
}

fn claude_try_parse_complete_json_record(value: &str) -> Option<Value> {
    if !value.trim_end().ends_with('}') {
        return None;
    }
    let parsed = serde_json::from_str::<Value>(value).ok()?;
    parsed.is_object().then_some(parsed)
}

fn claude_tool_input_fingerprint(input: &Value) -> Option<String> {
    let object = input.as_object()?;
    if object.is_empty() {
        return None;
    }
    serde_json::to_string(input).ok()
}

fn claude_tool_input_object(value: Option<&Value>) -> Value {
    value
        .filter(|input| input.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

/// Upstream `classifyToolItemType`.
fn claude_tool_item_type(tool_name: &str) -> &'static str {
    if tool_name == "mcp__synara__synara_update_plan" {
        return "plan";
    }
    let normalized = tool_name.to_lowercase();
    let mcp_separator = tool_name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.find("__"))
        .map(|offset| 5 + offset)
        .filter(|separator| *separator > 5);
    let native_tool_name = mcp_separator
        .and_then(|separator| tool_name.get(separator + 2..))
        .unwrap_or(tool_name);
    if matches!(
        native_tool_name.trim().to_lowercase().as_str(),
        "image_gen" | "image_edit" | "generate_image"
    ) {
        return "image_generation";
    }
    if normalized == "todowrite"
        || normalized.contains("todo")
        || matches!(
            normalized.as_str(),
            "taskcreate" | "taskupdate" | "taskget" | "tasklist"
        )
    {
        return "plan";
    }
    if mcp_separator.is_none() && normalized.contains("agent") {
        return "collab_agent_tool_call";
    }
    if normalized == "task"
        || normalized == "agent"
        || normalized.contains("subagent")
        || normalized.contains("sub-agent")
    {
        return "collab_agent_tool_call";
    }
    if normalized.contains("bash")
        || normalized.contains("command")
        || normalized.contains("shell")
        || normalized.contains("terminal")
    {
        return "command_execution";
    }
    if normalized.contains("edit")
        || normalized.contains("write")
        || normalized.contains("file")
        || normalized.contains("patch")
        || normalized.contains("replace")
        || normalized.contains("create")
        || normalized.contains("delete")
    {
        return "file_change";
    }
    if normalized.contains("mcp") {
        return "mcp_tool_call";
    }
    if normalized.contains("websearch") || normalized.contains("web search") {
        return "web_search";
    }
    if normalized.contains("image") {
        return "image_view";
    }
    "dynamic_tool_call"
}

fn claude_tool_item_title(item_type: &str) -> &'static str {
    match item_type {
        "plan" => "Plan",
        "command_execution" => "Command run",
        "file_change" => "File change",
        "mcp_tool_call" => "MCP tool call",
        "collab_agent_tool_call" => "Subagent task",
        "web_search" => "Web search",
        "image_view" => "Image view",
        "image_generation" => "Image generation",
        "dynamic_tool_call" => "Tool call",
        _ => "Item",
    }
}

fn claude_is_tool_lifecycle_item_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "command_execution"
            | "file_change"
            | "mcp_tool_call"
            | "dynamic_tool_call"
            | "collab_agent_tool_call"
            | "web_search"
            | "image_view"
            | "image_generation"
    )
}

fn claude_is_client_surfaced_tool(tool_name: &str) -> bool {
    matches!(tool_name, "AskUserQuestion" | "ExitPlanMode")
}

fn claude_tool_emits_item_activity(tool: &ClaudeStreamingToolUse) -> bool {
    !claude_is_client_surfaced_tool(&tool.tool_name)
        && claude_is_tool_lifecycle_item_type(tool.item_type)
}

fn claude_utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn claude_take_utf16(value: &str, limit: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for ch in value.chars() {
        let width = ch.len_utf16();
        if units + width > limit {
            break;
        }
        out.push(ch);
        units += width;
    }
    out
}

const CLAUDE_MAX_BUFFERED_TOOL_OUTPUT_CHARS: usize = 24_000;
const CLAUDE_BUFFERED_TEXT_TRUNCATION_MARKER: &str = "... [truncated]";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClaudeBufferedToolOutput {
    text: String,
    truncated: bool,
}

/// Upstream `appendCappedBufferedText`: cap in UTF-16 units (JS string length),
/// keeping the trailing truncation marker visible when the buffer grows past
/// the limit.
fn claude_append_capped_buffered_text(existing: &str, delta: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let existing_len = claude_utf16_len(existing);
    let delta_len = claude_utf16_len(delta);
    if existing_len + delta_len <= limit {
        let mut combined = String::with_capacity(existing.len() + delta.len());
        combined.push_str(existing);
        combined.push_str(delta);
        return combined;
    }
    let marker_len = claude_utf16_len(CLAUDE_BUFFERED_TEXT_TRUNCATION_MARKER);
    if limit <= marker_len {
        return claude_take_utf16(CLAUDE_BUFFERED_TEXT_TRUNCATION_MARKER, limit);
    }
    let mut combined = String::with_capacity(existing.len() + delta.len());
    combined.push_str(existing);
    combined.push_str(delta);
    let mut capped = claude_take_utf16(&combined, limit - marker_len);
    capped.push_str(CLAUDE_BUFFERED_TEXT_TRUNCATION_MARKER);
    capped
}

/// Upstream `appendBufferedToolOutput`: accumulate streamed tool output and
/// remember whether any part was dropped by the cap.
fn claude_append_buffered_tool_output(
    existing: &ClaudeBufferedToolOutput,
    delta: &str,
) -> ClaudeBufferedToolOutput {
    let combined_len = claude_utf16_len(&existing.text) + claude_utf16_len(delta);
    let truncated = existing.truncated || combined_len > CLAUDE_MAX_BUFFERED_TOOL_OUTPUT_CHARS;
    ClaudeBufferedToolOutput {
        text: claude_append_capped_buffered_text(
            &existing.text,
            delta,
            CLAUDE_MAX_BUFFERED_TOOL_OUTPUT_CHARS,
        ),
        truncated,
    }
}

/// Upstream `toolResultStreamKind`: only command runs and file changes stream
/// their tool result text as a content delta.
fn claude_tool_result_stream_kind(item_type: &str) -> Option<&'static str> {
    match item_type {
        "command_execution" => Some("command_output"),
        "file_change" => Some("file_change_output"),
        _ => None,
    }
}

/// Upstream ClaudeAdapter emits a `content.delta` carrying the extracted
/// tool_result text after the result `item.updated`; ingestion buffers it for
/// the matching item until completion.
fn claude_buffered_tool_output_from_result(
    item_type: &str,
    block: &Value,
) -> Option<ClaudeBufferedToolOutput> {
    claude_tool_result_stream_kind(item_type)?;
    let text = extract_claude_text_content(block.get("content").unwrap_or(&Value::Null));
    if text.is_empty() {
        return None;
    }
    Some(claude_append_buffered_tool_output(
        &ClaudeBufferedToolOutput::default(),
        &text,
    ))
}

fn claude_has_non_empty_string(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

/// Upstream `mergeBufferedToolOutputData`: attach the buffered output as
/// `rawOutput.output` unless structured output already exists, preserving any
/// existing `rawOutput` fields and adding the truncation flag when the cap hit.
fn claude_merge_buffered_tool_output_data(
    data: Value,
    buffered: &ClaudeBufferedToolOutput,
) -> Value {
    let mut base = data.as_object().cloned().unwrap_or_default();
    let existing_raw_output = match base.get("rawOutput") {
        Some(Value::Object(object)) => object.clone(),
        Some(Value::String(text)) if !text.trim().is_empty() => {
            let mut object = serde_json::Map::new();
            object.insert("output".to_string(), Value::String(text.clone()));
            object
        }
        _ => serde_json::Map::new(),
    };
    let has_structured_output = ["output", "stdout", "stderr"]
        .iter()
        .any(|key| claude_has_non_empty_string(existing_raw_output.get(*key)));
    let mut raw_output = existing_raw_output;
    if !has_structured_output {
        raw_output.insert("output".to_string(), Value::String(buffered.text.clone()));
    }
    if buffered.truncated {
        raw_output.insert("truncated".to_string(), Value::Bool(true));
    }
    base.insert("rawOutput".to_string(), Value::Object(raw_output));
    Value::Object(base)
}

fn claude_tool_request_detail_from_serialized(
    tool_name: &str,
    input: &Value,
    serialized: &str,
) -> String {
    let command_value = input
        .get("command")
        .filter(|value| !value.is_null())
        .or_else(|| input.get("cmd").filter(|value| !value.is_null()));
    if let Some(command) = command_value.and_then(Value::as_str) {
        let trimmed = command.trim();
        if !trimmed.is_empty() {
            return format!(
                "{tool_name}: {}",
                claude_take_utf16(trimmed, 400).trim_end()
            );
        }
    }
    if claude_utf16_len(serialized) <= 400 {
        return format!("{tool_name}: {serialized}");
    }
    format!("{tool_name}: {}...", claude_take_utf16(serialized, 397))
}

/// Upstream `summarizeToolRequest`.
fn claude_tool_request_detail(tool_name: &str, input: &Value) -> String {
    let serialized = serde_json::to_string(input).unwrap_or_else(|_| "null".to_string());
    claude_tool_request_detail_from_serialized(tool_name, input, &serialized)
}

fn claude_approval_request_detail(tool_name: &str, input: &Value) -> String {
    let serialized = serde_json::to_string(&redact_sensitive_json_fields(input))
        .unwrap_or_else(|_| "null".to_string());
    claude_tool_request_detail_from_serialized(tool_name, input, &serialized)
}

fn claude_worker_effort_tier(subagent_type: &str) -> Option<&'static str> {
    match subagent_type {
        "worker-low" => Some("low"),
        "worker-medium" => Some("medium"),
        "worker-high" => Some("high"),
        "worker-xhigh" => Some("xhigh"),
        _ => None,
    }
}

fn claude_tool_lifecycle_data(
    tool: &ClaudeStreamingToolUse,
    result: Option<&Value>,
    agent_state: Option<&str>,
) -> Value {
    let mut data = serde_json::Map::new();
    data.insert("toolCallId".to_string(), json!(tool.tool_use_id));
    data.insert("callId".to_string(), json!(tool.tool_use_id));
    data.insert("toolName".to_string(), json!(tool.tool_name));
    data.insert("input".to_string(), tool.input.clone());
    if tool.tool_name == "Task" || tool.tool_name == "Agent" {
        data.insert("receiverThreadId".to_string(), json!(tool.tool_use_id));
        if let Some(subagent_type) = tool.input.get("subagent_type").and_then(Value::as_str) {
            data.insert("agentType".to_string(), json!(subagent_type));
            if let Some(effort) = claude_worker_effort_tier(subagent_type) {
                data.insert("effort".to_string(), json!(effort));
            }
        }
        if let Some(description) = tool.input.get("description").and_then(Value::as_str) {
            data.insert("nickname".to_string(), json!(description));
        }
        if let Some(prompt) = tool.input.get("prompt").and_then(Value::as_str) {
            data.insert("prompt".to_string(), json!(prompt));
        }
        if let Some(model) = tool.input.get("model").and_then(Value::as_str) {
            data.insert("model".to_string(), json!(model));
        }
        if tool.input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            data.insert("background".to_string(), json!(true));
        }
    }
    if let Some(result) = result {
        data.insert("result".to_string(), result.clone());
    }
    if let Some(state) = agent_state {
        let mut status = serde_json::Map::new();
        status.insert("status".to_string(), json!(state));
        let mut states = serde_json::Map::new();
        states.insert(tool.tool_use_id.clone(), Value::Object(status));
        data.insert("agentStates".to_string(), Value::Object(states));
    }
    Value::Object(data)
}

fn claude_tool_activity_target(
    task_state: &ClaudeTaskState,
    parent_tool_use_id: &str,
    root_thread_id: &str,
    root_turn_id: &str,
) -> (String, String) {
    if !parent_tool_use_id.is_empty() {
        let resolved = claude_resolve_subagent_tool_use_id(task_state, parent_tool_use_id);
        if let Some(run) = task_state.run_history.get(&resolved) {
            return (
                run.child_thread_id.clone(),
                format!("subagent-{}", run.child_thread_id),
            );
        }
    }
    (root_thread_id.to_string(), root_turn_id.to_string())
}

#[allow(clippy::too_many_arguments)]
fn append_claude_tool_item_activity(
    conn: &rusqlite::Connection,
    task_state: &ClaudeTaskState,
    root_thread_id: &str,
    root_turn_id: &str,
    parent_tool_use_id: &str,
    event_kind: &str,
    tool: &ClaudeStreamingToolUse,
    status: &str,
    data: Value,
) {
    if !claude_tool_emits_item_activity(tool) {
        return;
    }
    let (thread_id, turn_id) =
        claude_tool_activity_target(task_state, parent_tool_use_id, root_thread_id, root_turn_id);
    let summary = if event_kind == "tool.started" {
        format!("{} started", tool.title)
    } else {
        tool.title.to_string()
    };
    let mut payload = serde_json::Map::new();
    payload.insert("itemType".to_string(), json!(tool.item_type));
    payload.insert("status".to_string(), json!(status));
    payload.insert("title".to_string(), json!(tool.title));
    if !tool.detail.is_empty() {
        payload.insert(
            "detail".to_string(),
            json!(claude_truncate_activity_detail(&tool.detail, 180)),
        );
    }
    payload.insert("data".to_string(), data);
    let _ = append_activity(
        conn,
        &thread_id,
        &turn_id,
        "tool",
        event_kind,
        &summary,
        &Value::Object(payload),
    );
}

fn claude_emit_tool_item_started(
    conn: &rusqlite::Connection,
    task_state: &ClaudeTaskState,
    root_thread_id: &str,
    root_turn_id: &str,
    parent_tool_use_id: &str,
    tool: &ClaudeStreamingToolUse,
) {
    let data = claude_tool_lifecycle_data(tool, None, None);
    append_claude_tool_item_activity(
        conn,
        task_state,
        root_thread_id,
        root_turn_id,
        parent_tool_use_id,
        "tool.started",
        tool,
        "inProgress",
        data,
    );
}

fn claude_emit_tool_item_updated(
    conn: &rusqlite::Connection,
    task_state: &ClaudeTaskState,
    root_thread_id: &str,
    root_turn_id: &str,
    parent_tool_use_id: &str,
    tool: &ClaudeStreamingToolUse,
) {
    let data = claude_tool_lifecycle_data(tool, None, None);
    append_claude_tool_item_activity(
        conn,
        task_state,
        root_thread_id,
        root_turn_id,
        parent_tool_use_id,
        "tool.updated",
        tool,
        "inProgress",
        data,
    );
}

fn claude_new_streaming_tool(
    tool_use_id: &str,
    tool_name: &str,
    input: Value,
) -> ClaudeStreamingToolUse {
    let item_type = claude_tool_item_type(tool_name);
    let title = claude_tool_item_title(item_type);
    let detail = claude_tool_request_detail(tool_name, &input);
    let fingerprint = claude_tool_input_fingerprint(&input);
    ClaudeStreamingToolUse {
        tool_use_id: tool_use_id.to_string(),
        tool_name: tool_name.to_string(),
        item_type,
        title,
        detail,
        input,
        partial_json: String::new(),
        last_emitted_input_fingerprint: fingerprint,
    }
}

fn claude_complete_frame_tool_key(
    streaming_tools: &HashMap<ClaudeStreamingToolKey, ClaudeStreamingToolUse>,
    parent_key: &str,
) -> ClaudeStreamingToolKey {
    let index = streaming_tools
        .keys()
        .filter(|(parent, _)| parent == parent_key)
        .map(|(_, index)| *index)
        .filter(|index| *index <= -1)
        .min()
        .map(|index| index - 1)
        .unwrap_or(-1);
    (parent_key.to_string(), index)
}

/// Upstream assistant-frame path: subagent conversations arrive as complete
/// messages rather than stream events, so their tool uses open in-flight items
/// here. The main conversation streams and opens from `content_block_start`;
/// opening here could duplicate a block whose stream start arrives afterwards.
/// Tool-use ids already open from streaming dedupe any overlap.
fn claude_track_complete_frame_tool(
    task_state: &mut ClaudeTaskState,
    streaming_tools: &mut HashMap<ClaudeStreamingToolKey, ClaudeStreamingToolUse>,
    frame: &Value,
    block: &Value,
) -> Option<(ClaudeStreamingToolKey, ClaudeStreamingToolUse)> {
    let parent_key = claude_streaming_parent_key(frame);
    if parent_key.is_empty() {
        return None;
    }
    let block_type = block.get("type").and_then(Value::as_str)?;
    if !matches!(block_type, "tool_use" | "server_tool_use" | "mcp_tool_use") {
        return None;
    }
    let tool_use_id = block
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let tool_name = block
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    if claude_is_client_surfaced_tool(tool_name) {
        return None;
    }
    if streaming_tools
        .values()
        .any(|tool| tool.tool_use_id == tool_use_id)
    {
        return None;
    }
    let input = claude_tool_input_object(block.get("input"));
    let resolved_parent = claude_resolve_subagent_tool_use_id(task_state, &parent_key);
    if task_state.run_history.contains_key(&resolved_parent) {
        task_state
            .tool_owners
            .insert(tool_use_id.to_string(), resolved_parent);
    }
    let key = claude_complete_frame_tool_key(streaming_tools, &parent_key);
    let tool = claude_new_streaming_tool(tool_use_id, tool_name, input);
    streaming_tools.insert(key.clone(), tool.clone());
    Some((key, tool))
}

fn claude_take_in_flight_tool(
    streaming_tools: &mut HashMap<ClaudeStreamingToolKey, ClaudeStreamingToolUse>,
    tool_use_id: &str,
) -> Option<(ClaudeStreamingToolKey, ClaudeStreamingToolUse)> {
    let key = streaming_tools
        .iter()
        .find(|(_, tool)| tool.tool_use_id == tool_use_id)
        .map(|(key, _)| key.clone())?;
    let tool = streaming_tools.remove(&key)?;
    Some((key, tool))
}

fn claude_settle_streaming_tools_at_turn_end(
    conn: &rusqlite::Connection,
    task_state: &ClaudeTaskState,
    root_thread_id: &str,
    root_turn_id: &str,
    streaming_tools: &mut HashMap<ClaudeStreamingToolKey, ClaudeStreamingToolUse>,
    turn_status: &str,
) {
    let entries: Vec<(ClaudeStreamingToolKey, ClaudeStreamingToolUse)> =
        streaming_tools.drain().collect();
    let completed_status = if turn_status == "completed" {
        "completed"
    } else {
        "failed"
    };
    for (key, tool) in entries {
        let is_subagent_launch = tool.tool_name == "Task" || tool.tool_name == "Agent";
        let aborted_state = if turn_status != "completed"
            && is_subagent_launch
            && task_state
                .run_history
                .get(&tool.tool_use_id)
                .is_some_and(|run| !run.background)
        {
            Some(turn_status)
        } else {
            None
        };
        let data = claude_tool_lifecycle_data(&tool, None, aborted_state);
        append_claude_tool_item_activity(
            conn,
            task_state,
            root_thread_id,
            root_turn_id,
            &key.0,
            "tool.completed",
            &tool,
            completed_status,
            data,
        );
    }
}

fn claude_todo_tasks_update(
    tool_use_id: &str,
    tool_name: &str,
    input: &Value,
    last_input_fingerprints: &mut HashMap<String, String>,
) -> Option<Value> {
    if tool_name != "TodoWrite" {
        return None;
    }
    let fingerprint = claude_tool_input_fingerprint(input)?;
    if last_input_fingerprints
        .get(tool_use_id)
        .is_some_and(|last| last == &fingerprint)
    {
        return None;
    }
    last_input_fingerprints.insert(tool_use_id.to_string(), fingerprint);
    crate::claude_tasks::todo_payload(input)
}

fn claude_emit_todo_tasks_update(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    tool_use_id: &str,
    tool_name: &str,
    input: &Value,
    last_input_fingerprints: &mut HashMap<String, String>,
) {
    if let Some(payload) =
        claude_todo_tasks_update(tool_use_id, tool_name, input, last_input_fingerprints)
    {
        let _ = append_activity(
            conn,
            thread_id,
            turn_id,
            "info",
            "turn.tasks.updated",
            "Task list updated",
            &payload,
        );
    }
}

fn claude_record_streamed_tool_input(
    task_state: &mut ClaudeTaskState,
    pending_tools: &mut HashMap<String, (String, Value)>,
    root_thread_id: &str,
    tool_use_id: &str,
    tool_name: &str,
    input: &Value,
) {
    pending_tools.insert(tool_use_id.to_string(), (tool_name.to_string(), input.clone()));
    if (tool_name == "Task" || tool_name == "Agent")
        && input.as_object().is_some_and(|object| !object.is_empty())
    {
        let description = input
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| input.get("subagent_type").and_then(Value::as_str))
            .unwrap_or("Task subagent");
        let _ = claude_ensure_subagent_run(
            task_state,
            root_thread_id,
            tool_use_id,
            Some(description),
            Some(input.clone()),
        );
    }
}

fn claude_track_streamed_tool_start(
    task_state: &mut ClaudeTaskState,
    pending_tools: &mut HashMap<String, (String, Value)>,
    root_thread_id: &str,
    frame: &Value,
    index: i64,
    block: &Value,
) -> Option<(ClaudeStreamingToolKey, ClaudeStreamingToolUse)> {
    let block_type = block.get("type").and_then(Value::as_str)?;
    if !matches!(block_type, "tool_use" | "server_tool_use" | "mcp_tool_use") {
        return None;
    }
    let tool_use_id = block
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?;
    let tool_name = block
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    let input = claude_tool_input_object(block.get("input"));
    if let Some(parent_tool_use_id) = frame
        .get("parent_tool_use_id")
        .and_then(Value::as_str)
        .filter(|parent| !parent.is_empty())
    {
        let resolved_parent = claude_resolve_subagent_tool_use_id(task_state, parent_tool_use_id);
        if task_state.run_history.contains_key(&resolved_parent) {
            task_state
                .tool_owners
                .insert(tool_use_id.to_string(), resolved_parent);
        }
    }
    claude_record_streamed_tool_input(
        task_state,
        pending_tools,
        root_thread_id,
        tool_use_id,
        tool_name,
        &input,
    );
    Some((
        claude_streaming_tool_key(frame, index),
        claude_new_streaming_tool(tool_use_id, tool_name, input),
    ))
}

fn claude_apply_streamed_tool_delta(
    streaming_tools: &mut HashMap<ClaudeStreamingToolKey, ClaudeStreamingToolUse>,
    task_state: &mut ClaudeTaskState,
    pending_tools: &mut HashMap<String, (String, Value)>,
    todo_input_fingerprints: &mut HashMap<String, String>,
    root_thread_id: &str,
    frame: &Value,
    event: &Value,
) -> ClaudeStreamedToolDelta {
    if event.pointer("/delta/type").and_then(Value::as_str) != Some("input_json_delta") {
        return ClaudeStreamedToolDelta::default();
    }
    let Some(index) = event.get("index").and_then(Value::as_i64) else {
        return ClaudeStreamedToolDelta::default();
    };
    let Some(partial_json) = event
        .pointer("/delta/partial_json")
        .and_then(Value::as_str)
    else {
        return ClaudeStreamedToolDelta::default();
    };
    let key = claude_streaming_tool_key(frame, index);
    let parsed = {
        let Some(tool) = streaming_tools.get_mut(&key) else {
            return ClaudeStreamedToolDelta::default();
        };
        tool.partial_json.push_str(partial_json);
        let Some(input) = claude_try_parse_complete_json_record(&tool.partial_json) else {
            return ClaudeStreamedToolDelta::default();
        };
        tool.detail = claude_tool_request_detail(&tool.tool_name, &input);
        tool.input = input.clone();
        let fingerprint = claude_tool_input_fingerprint(&input);
        let changed = fingerprint.as_deref().is_some_and(|next| {
            tool.last_emitted_input_fingerprint.as_deref() != Some(next)
        });
        if changed {
            tool.last_emitted_input_fingerprint = fingerprint;
        }
        (
            tool.tool_use_id.clone(),
            tool.tool_name.clone(),
            input,
            changed,
        )
    };
    let (tool_use_id, tool_name, input, changed) = parsed;
    claude_record_streamed_tool_input(
        task_state,
        pending_tools,
        root_thread_id,
        &tool_use_id,
        &tool_name,
        &input,
    );
    let todo_payload =
        claude_todo_tasks_update(&tool_use_id, &tool_name, &input, todo_input_fingerprints);
    let item_updated = if changed {
        streaming_tools
            .get(&key)
            .filter(|tool| claude_tool_emits_item_activity(tool))
            .cloned()
            .map(|tool| (key.clone(), tool))
    } else {
        None
    };
    ClaudeStreamedToolDelta {
        parsed: true,
        todo_payload,
        item_updated,
    }
}

fn claude_subagent_run_for_task(
    state: &mut ClaudeTaskState,
    tool_use_id: Option<&str>,
    task_id: &str,
) -> Option<ClaudeSubagentRun> {
    if let Some(tool_id) = tool_use_id.filter(|id| !id.is_empty()) {
        let resolved = claude_resolve_subagent_tool_use_id(state, tool_id);
        if let Some(run) = state.runs.get(&resolved).cloned() {
            if run.task_id.is_none() {
                let mut updated = run.clone();
                updated.task_id = Some(task_id.to_string());
                claude_update_subagent_run(state, updated.clone());
                return Some(updated);
            }
            return Some(run);
        }
    }
    state
        .runs
        .values()
        .find(|run| run.task_id.as_deref() == Some(task_id))
        .cloned()
}

fn claude_settle_subagent_run(
    state: &mut ClaudeTaskState,
    terminal_task_ids: &mut HashSet<String>,
    tool_use_id: &str,
    status: &str,
) {
    let Some(run) = state.runs.remove(tool_use_id) else {
        return;
    };
    if let Some(task_id) = run.task_id.as_ref() {
        terminal_task_ids.insert(task_id.clone());
        state.foreground_tasks.remove(task_id);
    }
    state
        .settled_tool_use_ids
        .insert(run.tool_use_id, status.to_string());
}

fn claude_task_activity_target(
    state: &ClaudeTaskState,
    target: &ClaudeTaskTarget,
    root_thread_id: &str,
    root_turn_id: &str,
) -> Option<(String, String)> {
    match target {
        ClaudeTaskTarget::Root => Some((root_thread_id.to_string(), root_turn_id.to_string())),
        ClaudeTaskTarget::Subagent(tool_use_id) => state.run_history.get(tool_use_id).map(|run| {
            (
                run.child_thread_id.clone(),
                format!("subagent-{}", run.child_thread_id),
            )
        }),
    }
}

fn append_claude_task_activity(
    conn: &rusqlite::Connection,
    state: &ClaudeTaskState,
    target: &ClaudeTaskTarget,
    root_thread_id: &str,
    root_turn_id: &str,
    tone: &str,
    kind: &str,
    summary: &str,
    payload: &Value,
) {
    if let Some((thread_id, turn_id)) =
        claude_task_activity_target(state, target, root_thread_id, root_turn_id)
    {
        let _ = append_activity(
            conn,
            &thread_id,
            &turn_id,
            tone,
            kind,
            summary,
            payload,
        );
    }
}

fn append_claude_task_warning(
    conn: &rusqlite::Connection,
    state: &ClaudeTaskState,
    target: &ClaudeTaskTarget,
    root_thread_id: &str,
    root_turn_id: &str,
    message: &str,
    detail: &Value,
) {
    if let Some((thread_id, turn_id)) =
        claude_task_activity_target(state, target, root_thread_id, root_turn_id)
    {
        append_claude_runtime_warning(conn, &thread_id, &turn_id, message, Some(detail));
    }
}

fn claude_handle_task_started(
    conn: &rusqlite::Connection,
    root_thread_id: &str,
    root_turn_id: &str,
    state: &mut ClaudeTaskState,
    terminal_task_ids: &mut HashSet<String>,
    pending_tools: &HashMap<String, (String, Value)>,
    frame: &Value,
) {
    let Some(task_id) = frame
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|task_id| !task_id.is_empty())
    else {
        return;
    };
    terminal_task_ids.remove(task_id);
    state.foreground_tasks.remove(task_id);

    let message_tool_use_id = frame
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|tool_id| !tool_id.is_empty());
    let known_subagent_tool_use_id = state.tool_use_id_by_task_id.get(task_id).cloned();
    if let Some(known) = &known_subagent_tool_use_id {
        if state.run_history.contains_key(known) {
            let stale_aliases: Vec<String> = state
                .tool_use_id_aliases
                .iter()
                .filter(|(alias, owner)| {
                    *owner == known && Some(alias.as_str()) != message_tool_use_id
                })
                .map(|(alias, _)| alias.clone())
                .collect();
            for alias in stale_aliases {
                state.tool_use_id_aliases.remove(&alias);
            }
        }
    }
    if let (Some(tool_id), Some(known)) = (message_tool_use_id, &known_subagent_tool_use_id) {
        if known != tool_id && state.run_history.contains_key(known) {
            state
                .tool_use_id_aliases
                .insert(tool_id.to_string(), known.clone());
        }
    }

    let subagent_type = frame
        .get("subagent_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let task_type = frame
        .get("task_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let resume_owner = message_tool_use_id.and_then(|tool_id| state.tool_owners.get(tool_id).cloned());
    let resume_tool_name = message_tool_use_id
        .and_then(|tool_id| pending_tools.get(tool_id))
        .map(|(name, _)| name.as_str())
        .unwrap_or("");
    let recovering_expired_run = known_subagent_tool_use_id
        .as_ref()
        .is_none_or(|known| !state.run_history.contains_key(known))
        && resume_tool_name == "SendMessage"
        && (subagent_type.is_some() || task_type == "local_agent");
    if recovering_expired_run {
        if let Some(tool_id) = message_tool_use_id {
            let recovered_tool_id = match &known_subagent_tool_use_id {
                Some(known) if !state.task_owners.contains_key(task_id) => known.clone(),
                _ => format!("task:{task_id}"),
            };
            state
                .tool_use_id_aliases
                .insert(tool_id.to_string(), recovered_tool_id.clone());
            if let Some(owner) = resume_owner {
                state.tool_owners.insert(recovered_tool_id, owner);
            }
        }
    }

    let started_tool_use_id =
        message_tool_use_id.map(|tool_id| claude_resolve_subagent_tool_use_id(state, tool_id));
    let eligible = started_tool_use_id.as_ref().is_some_and(|tool_id| {
        subagent_type.is_some()
            || recovering_expired_run
            || state.runs.contains_key(tool_id)
            || state.run_history.contains_key(tool_id)
    });
    let mut started_run: Option<ClaudeSubagentRun> = None;
    if eligible {
        let tool_id = started_tool_use_id.clone().unwrap_or_default();
        let resumed =
            state.settled_tool_use_ids.remove(&tool_id).is_some() || recovering_expired_run;
        let launch_input = message_tool_use_id
            .and_then(|raw_tool_id| pending_tools.get(raw_tool_id))
            .map(|(_, input)| input.clone());
        let description = frame
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let title = description.or(subagent_type);
        if let Some(mut run) =
            claude_ensure_subagent_run(state, root_thread_id, &tool_id, title, launch_input)
        {
            if run
                .title
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                if let Some(title) = title {
                    run.title = Some(title.to_string());
                }
            }
            run.task_id = Some(task_id.to_string());
            if frame.get("is_backgrounded").and_then(Value::as_bool) == Some(true) || resumed {
                run.background = true;
            }
            if !state.runs.contains_key(&tool_id) {
                state.runs.insert(tool_id.clone(), run.clone());
            }
            claude_update_subagent_run(state, run.clone());
            state
                .tool_use_id_by_task_id
                .insert(task_id.to_string(), tool_id);
            started_run = Some(run);
        }
    } else if let Some(tool_id) = started_tool_use_id.as_ref() {
        let owner_tool_use_id = state.tool_owners.get(tool_id).cloned();
        state.task_owners.insert(
            task_id.to_string(),
            owner_tool_use_id.unwrap_or_else(|| root_thread_id.to_string()),
        );
        state
            .tool_use_id_by_task_id
            .insert(task_id.to_string(), tool_id.clone());
    }

    let (started_target, owner_run) =
        claude_resolve_task_event_owner(state, task_id, message_tool_use_id);
    let owner_run = owner_run.or(started_run);
    if frame.get("is_backgrounded").and_then(Value::as_bool) == Some(false)
        && started_target == ClaudeTaskTarget::Root
        && owner_run.as_ref().is_none_or(|run| !run.background)
    {
        state.foreground_tasks.insert(
            task_id.to_string(),
            owner_run.as_ref().map(|run| run.tool_use_id.clone()),
        );
    }

    let description = frame
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let summary = if task_type == "plan" {
        "Plan task started".to_string()
    } else if !task_type.is_empty() {
        format!("{task_type} task started")
    } else {
        "Task started".to_string()
    };
    let mut payload = serde_json::Map::new();
    payload.insert("taskId".into(), json!(task_id));
    if !task_type.is_empty() {
        payload.insert("taskType".into(), json!(task_type));
    }
    if let Some(subagent_type) = subagent_type {
        payload.insert("subagentType".into(), json!(subagent_type));
    }
    if let Some(tool_id) = owner_run
        .as_ref()
        .map(|run| run.tool_use_id.clone())
        .or_else(|| message_tool_use_id.map(str::to_string))
    {
        payload.insert("toolUseId".into(), json!(tool_id));
    }
    if let Some(description) = description {
        payload.insert("detail".into(), json!(description));
    }
    append_claude_task_activity(
        conn,
        state,
        &started_target,
        root_thread_id,
        root_turn_id,
        "info",
        "task.started",
        &summary,
        &Value::Object(payload),
    );
}

fn claude_handle_task_updated(
    conn: &rusqlite::Connection,
    root_thread_id: &str,
    root_turn_id: &str,
    state: &mut ClaudeTaskState,
    terminal_task_ids: &mut HashSet<String>,
    known_background_task_ids: &mut HashSet<String>,
    frame: &Value,
) {
    let Some(task_id) = frame
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|task_id| !task_id.is_empty())
    else {
        return;
    };
    let patch = frame.get("patch");
    let status = patch
        .and_then(|patch| patch.get("status"))
        .and_then(Value::as_str);
    let is_backgrounded = patch
        .and_then(|patch| patch.get("is_backgrounded"))
        .and_then(Value::as_bool);
    if status.is_none() && is_backgrounded.is_none() {
        return;
    }
    let is_terminal = matches!(status, Some("completed" | "failed" | "killed"));
    if !is_terminal && terminal_task_ids.contains(task_id) {
        return;
    }
    if is_terminal {
        terminal_task_ids.insert(task_id.to_string());
    }
    if is_terminal || is_backgrounded == Some(true) {
        state.foreground_tasks.remove(task_id);
    }
    if is_terminal || is_backgrounded == Some(false) {
        known_background_task_ids.remove(task_id);
    }
    let run_for_task = state
        .runs
        .values()
        .find(|run| run.task_id.as_deref() == Some(task_id))
        .cloned();
    if let Some(mut run) = run_for_task.clone() {
        if !is_terminal {
            if let Some(background) = is_backgrounded {
                run.background = background;
                claude_update_subagent_run(state, run);
            }
        }
    }
    let (owner_target, owner_run) = claude_resolve_task_event_owner(state, task_id, None);
    if is_backgrounded == Some(false)
        && !terminal_task_ids.contains(task_id)
        && owner_target == ClaudeTaskTarget::Root
    {
        state.foreground_tasks.insert(
            task_id.to_string(),
            owner_run.as_ref().map(|run| run.tool_use_id.clone()),
        );
    }
    let error = patch
        .and_then(|patch| patch.get("error"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let summary = match status {
        Some("paused") => "Task paused",
        Some("killed") => "Task killed",
        _ if is_backgrounded == Some(true) => "Task moved to background",
        _ => "Task updated",
    };
    let tone = if status == Some("failed") {
        "error"
    } else {
        "info"
    };
    let mut payload = serde_json::Map::new();
    payload.insert("taskId".into(), json!(task_id));
    if let Some(status) = status {
        payload.insert("status".into(), json!(status));
    }
    if let Some(background) = is_backgrounded {
        payload.insert("isBackgrounded".into(), json!(background));
    }
    if let Some(tool_id) = owner_run.as_ref().map(|run| run.tool_use_id.clone()) {
        payload.insert("toolUseId".into(), json!(tool_id));
    }
    if let Some(error) = error {
        payload.insert("detail".into(), json!(error));
    }
    append_claude_task_activity(
        conn,
        state,
        &owner_target,
        root_thread_id,
        root_turn_id,
        tone,
        "task.updated",
        summary,
        &Value::Object(payload),
    );
    if is_terminal {
        if let (Some(status), Some(run)) = (status, run_for_task) {
            let settled_status = match status {
                "completed" => "completed",
                "failed" => "failed",
                _ => "stopped",
            };
            claude_settle_subagent_run(state, terminal_task_ids, &run.tool_use_id, settled_status);
        }
    }
}

fn claude_handle_task_progress_or_notification(
    conn: &rusqlite::Connection,
    root_thread_id: &str,
    root_turn_id: &str,
    state: &mut ClaudeTaskState,
    terminal_task_ids: &mut HashSet<String>,
    known_background_task_ids: &mut HashSet<String>,
    pending_tools: &HashMap<String, (String, Value)>,
    frame: &Value,
    is_notification: bool,
) {
    let Some(task_id) = frame
        .get("task_id")
        .and_then(Value::as_str)
        .filter(|task_id| !task_id.is_empty())
    else {
        return;
    };
    let raw_tool_use_id = frame
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|tool_id| !tool_id.is_empty());
    if let Some(tool_use_id) = raw_tool_use_id {
        let current_tool_id = state.tool_use_id_by_task_id.get(task_id).cloned();
        let resolved_tool_id = claude_resolve_subagent_tool_use_id(state, tool_use_id);
        if let Some(current) = current_tool_id {
            if current != resolved_tool_id {
                return;
            }
        } else if !state.task_owners.contains_key(task_id)
            && !(pending_tools.contains_key(tool_use_id)
                && !state.tool_owners.contains_key(tool_use_id))
        {
            return;
        }
    }
    if is_notification {
        terminal_task_ids.insert(task_id.to_string());
        state.foreground_tasks.remove(task_id);
        known_background_task_ids.remove(task_id);
    } else if terminal_task_ids.contains(task_id) {
        return;
    }

    let (owner_target, owner_run) =
        claude_resolve_task_event_owner(state, task_id, raw_tool_use_id);
    let progress_run = owner_run.clone();
    let mut payload = serde_json::Map::new();
    payload.insert("taskId".into(), json!(task_id));
    if is_notification {
        if let Some(status) = frame.get("status").and_then(Value::as_str) {
            payload.insert("status".into(), json!(status));
        }
        if let Some(summary) = frame
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            payload.insert("summary".into(), json!(summary));
            payload.insert("detail".into(), json!(summary));
        }
        if let Some(usage) = frame.get("usage").filter(|usage| usage.is_object()) {
            payload.insert("usage".into(), usage.clone());
        }
        if let Some(tool_id) = owner_run.as_ref().map(|run| run.tool_use_id.clone()) {
            payload.insert("toolUseId".into(), json!(tool_id));
        }
    } else {
        let description = frame
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Task");
        payload.insert("description".into(), json!(description));
        let summary = frame
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        payload.insert("detail".into(), json!(summary.unwrap_or(description)));
        if let Some(summary) = summary {
            payload.insert("summary".into(), json!(summary));
        }
        if let Some(usage) = frame.get("usage").filter(|usage| usage.is_object()) {
            payload.insert("usage".into(), usage.clone());
        }
        if let Some(last_tool_name) = frame
            .get("last_tool_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            payload.insert("lastToolName".into(), json!(last_tool_name));
        }
        if let Some(run) = &progress_run {
            payload.insert("toolUseId".into(), json!(run.tool_use_id));
            if let Some(title) = run
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
            {
                payload.insert("subagentTitle".into(), json!(title));
            }
        }
        if let Some(status) = frame.get("status").and_then(Value::as_str) {
            payload.insert("status".into(), json!(status));
        }
    }
    let has_tool_use_id = payload.get("toolUseId").is_some();
    let (kind, summary) = if is_notification {
        ("task.updated", "Subagent update")
    } else if has_tool_use_id {
        ("task.progress", "Subagent progress")
    } else {
        ("task.progress", "Reasoning update")
    };
    append_claude_task_activity(
        conn,
        state,
        &owner_target,
        root_thread_id,
        root_turn_id,
        "info",
        kind,
        summary,
        &Value::Object(payload),
    );

    let progress_run = if is_notification {
        claude_subagent_run_for_task(state, raw_tool_use_id, task_id).or_else(|| {
            raw_tool_use_id.and_then(|tool_id| {
                let resolved = claude_resolve_subagent_tool_use_id(state, tool_id);
                state.run_history.get(&resolved).cloned()
            })
        })
    } else {
        progress_run.or_else(|| {
            raw_tool_use_id.and_then(|tool_id| {
                let resolved = claude_resolve_subagent_tool_use_id(state, tool_id);
                state.run_history.get(&resolved).cloned()
            })
        })
    };
    if let Some(run) = progress_run {
        let text = frame
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| frame.get("description").and_then(Value::as_str))
            .unwrap_or("");
        if !text.trim().is_empty() {
            let line = format!("{}\n", text.trim());
            crate::subagent_threads::append_subagent_text(
                &run.child_thread_id,
                &run.child_message_id,
                &line,
                true,
            );
        }
        if is_notification {
            crate::subagent_threads::append_subagent_text(
                &run.child_thread_id,
                &run.child_message_id,
                "",
                false,
            );
        }
    }
    if is_notification {
        if let Some(run) = claude_subagent_run_for_task(state, raw_tool_use_id, task_id) {
            let settled_status = match frame.get("status").and_then(Value::as_str) {
                Some("failed") => "failed",
                Some("stopped") => "stopped",
                _ => "completed",
            };
            claude_settle_subagent_run(state, terminal_task_ids, &run.tool_use_id, settled_status);
        }
    }
}

fn claude_handle_background_tasks_changed(
    conn: &rusqlite::Connection,
    root_thread_id: &str,
    root_turn_id: &str,
    state: &mut ClaudeTaskState,
    known_background_task_ids: &mut HashSet<String>,
    terminal_task_ids: &HashSet<String>,
    pending_tools: &HashMap<String, (String, Value)>,
    frame: &Value,
) {
    let snapshot_tasks: Vec<Value> = frame
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| {
            tasks
                .iter()
                .filter(|task| {
                    task.get("task_id")
                        .and_then(Value::as_str)
                        .is_none_or(|task_id| !terminal_task_ids.contains(task_id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let added: Vec<Value> = snapshot_tasks
        .iter()
        .filter(|task| {
            task.get("task_id")
                .and_then(Value::as_str)
                .is_none_or(|task_id| !known_background_task_ids.contains(task_id))
        })
        .cloned()
        .collect();
    known_background_task_ids.clear();
    for task in &snapshot_tasks {
        if let Some(task_id) = task.get("task_id").and_then(Value::as_str) {
            known_background_task_ids.insert(task_id.to_string());
            state.foreground_tasks.remove(task_id);
        }
    }
    let announced: Vec<Value> = added
        .into_iter()
        .filter(|task| !claude_background_task_is_ambient(task))
        .collect();
    if announced.is_empty() {
        return;
    }
    let mut owners_by_task: Vec<(String, ClaudeTaskTarget)> = Vec::new();
    for task in &snapshot_tasks {
        let Some(task_id) = task.get("task_id").and_then(Value::as_str) else {
            continue;
        };
        let target = claude_resolve_background_task_owner(state, pending_tools, task);
        if let ClaudeTaskTarget::Subagent(owner_tool_use_id) = &target {
            let task_type = task.get("task_type").and_then(Value::as_str).unwrap_or("");
            if task_type != "local_agent"
                && !state.task_owners.contains_key(task_id)
                && !state.tool_use_id_by_task_id.contains_key(task_id)
            {
                state
                    .task_owners
                    .insert(task_id.to_string(), owner_tool_use_id.clone());
            }
        }
        owners_by_task.push((task_id.to_string(), target));
    }
    let mut owners: Vec<ClaudeTaskTarget> = Vec::new();
    for (_, target) in &owners_by_task {
        if !owners.contains(target) {
            owners.push(target.clone());
        }
    }
    for owner in owners {
        let owned_added: Vec<&Value> = announced
            .iter()
            .filter(|task| {
                let task_id = task.get("task_id").and_then(Value::as_str).unwrap_or("");
                owners_by_task
                    .iter()
                    .any(|(id, target)| id == task_id && *target == owner)
            })
            .collect();
        if owned_added.is_empty() {
            continue;
        }
        let owned_tasks: Vec<Value> = snapshot_tasks
            .iter()
            .filter(|task| {
                if claude_background_task_is_ambient(task) {
                    return false;
                }
                let task_id = task.get("task_id").and_then(Value::as_str).unwrap_or("");
                owners_by_task
                    .iter()
                    .any(|(id, target)| id == task_id && *target == owner)
            })
            .cloned()
            .collect();
        let labels: Vec<String> = owned_added
            .iter()
            .map(|task| {
                task.get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        task.get("task_type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string()
                    })
            })
            .collect();
        let notice = if labels.len() == 1 {
            labels[0].clone()
        } else {
            format!("{} tasks: {}", labels.len(), labels.join(", "))
                .chars()
                .take(200)
                .collect()
        };
        let mut detail = frame.clone();
        if let Some(object) = detail.as_object_mut() {
            object.insert("tasks".to_string(), Value::Array(owned_tasks));
        }
        append_claude_task_warning(
            conn,
            state,
            &owner,
            root_thread_id,
            root_turn_id,
            &notice,
            &detail,
        );
    }
}

fn claude_settle_foreground_tasks_at_turn_end(
    conn: &rusqlite::Connection,
    root_thread_id: &str,
    root_turn_id: &str,
    state: &mut ClaudeTaskState,
    terminal_task_ids: &mut HashSet<String>,
    known_background_task_ids: &HashSet<String>,
    status: &str,
) {
    let turn_status = match status {
        "completed" => "completed",
        "failed" => "failed",
        _ => "stopped",
    };
    let entries: Vec<(String, Option<String>)> = state.foreground_tasks.drain().collect();
    for (task_id, tool_use_id) in entries {
        let run = tool_use_id
            .as_deref()
            .and_then(|id| state.run_history.get(id).cloned());
        if run.as_ref().is_some_and(|run| run.background)
            || known_background_task_ids.contains(&task_id)
        {
            continue;
        }
        let settled_status = tool_use_id
            .as_deref()
            .and_then(|id| state.settled_tool_use_ids.get(id).cloned())
            .unwrap_or_else(|| turn_status.to_string());
        terminal_task_ids.insert(task_id.clone());
        let mut payload = serde_json::Map::new();
        payload.insert("taskId".into(), json!(task_id));
        payload.insert("status".into(), json!(settled_status));
        if let Some(tool_id) = tool_use_id.as_ref() {
            payload.insert("toolUseId".into(), json!(tool_id));
        }
        let summary = match settled_status.as_str() {
            "failed" => "Task failed",
            "stopped" => "Task stopped",
            _ => "Task completed",
        };
        let tone = if settled_status == "failed" {
            "error"
        } else {
            "info"
        };
        append_claude_task_activity(
            conn,
            state,
            &ClaudeTaskTarget::Root,
            root_thread_id,
            root_turn_id,
            tone,
            "task.completed",
            summary,
            &Value::Object(payload),
        );
        if let Some(tool_id) = tool_use_id.as_deref() {
            claude_settle_subagent_run(state, terminal_task_ids, tool_id, &settled_status);
        }
    }
}

/// Upstream `case "background_tasks_changed"`: REPLACE semantics. The SDK
/// sends the full live background set; only newly backgrounded, non-ambient
/// work is announced, and the notice carries the full (non-ambient) set so
/// ingestion can fold outstanding background tasks. Removals settle through
/// their own task lifecycle events and announce nothing.
#[cfg(test)]
fn claude_background_task_notice(
    known_task_ids: &mut HashSet<String>,
    terminal_task_ids: &HashSet<String>,
    frame: &Value,
) -> Option<(String, Value)> {
    let tasks: Vec<Value> = frame
        .get("tasks")
        .and_then(Value::as_array)
        .map(|tasks| {
            tasks
                .iter()
                .filter(|task| {
                    task.get("task_id")
                        .and_then(Value::as_str)
                        .is_none_or(|task_id| !terminal_task_ids.contains(task_id))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let added: Vec<Value> = tasks
        .iter()
        .filter(|task| {
            task.get("task_id")
                .and_then(Value::as_str)
                .is_none_or(|task_id| !known_task_ids.contains(task_id))
        })
        .cloned()
        .collect();
    known_task_ids.clear();
    for task in &tasks {
        if let Some(task_id) = task.get("task_id").and_then(Value::as_str) {
            known_task_ids.insert(task_id.to_string());
        }
    }
    // Ambient tasks are Claude's own housekeeping: tracked above for turn-end
    // settling, but never announced or listed.
    let announced: Vec<&Value> = added
        .iter()
        .filter(|task| !claude_background_task_is_ambient(task))
        .collect();
    if announced.is_empty() {
        return None;
    }
    let labels: Vec<String> = announced
        .iter()
        .map(|task| {
            task.get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    task.get("task_type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
        })
        .collect();
    let notice = if announced.len() == 1 {
        labels[0].clone()
    } else {
        format!("{} tasks: {}", announced.len(), labels.join(", "))
            .chars()
            .take(200)
            .collect()
    };
    let mut detail = frame.clone();
    let owned_tasks: Vec<Value> = tasks
        .iter()
        .filter(|task| !claude_background_task_is_ambient(task))
        .cloned()
        .collect();
    if let Some(object) = detail.as_object_mut() {
        object.insert("tasks".to_string(), Value::Array(owned_tasks));
    }
    Some((notice, detail))
}

fn claude_api_retry_warning(frame: &Value) -> Option<(String, Value)> {
    let error = frame.get("error").and_then(Value::as_str).unwrap_or("");
    let attempt = frame.get("attempt").and_then(Value::as_f64);
    let max_retries = frame.get("max_retries").and_then(Value::as_f64);
    let suppressed = attempt
        .zip(max_retries)
        .is_some_and(|(attempt, max_retries)| attempt < 3.0f64.min(max_retries))
        && error != "rate_limit";
    if suppressed {
        return None;
    }
    let reason = if error == "rate_limit" {
        "rate limited".to_string()
    } else {
        match frame.get("error_status") {
            Some(Value::Null) => "connection error".to_string(),
            Some(Value::Number(value)) => format!("HTTP {value}"),
            Some(Value::String(value)) => format!("HTTP {value}"),
            Some(value) => format!("HTTP {value}"),
            None => "HTTP undefined".to_string(),
        }
    };
    let message = format!("Claude API error ({reason}), retrying.");
    let mut detail = frame.clone();
    if let Some(object) = detail.as_object_mut() {
        object.insert("willRetry".to_string(), json!(true));
    }
    Some((message, detail))
}

fn claude_runtime_warning_activity(message: &str, detail: Option<&Value>) -> (String, Value) {
    let truncated = claude_truncate_activity_detail(message, 2_000);
    let detail_subtype = detail
        .and_then(|value| value.get("subtype"))
        .and_then(Value::as_str);
    let is_claude_retry = detail_subtype == Some("api_retry");
    // Backgrounding notices ride on the SDK `background_tasks_changed` message
    // but present as a plain info line, not a runtime warning.
    let is_background_move = detail_subtype == Some("background_tasks_changed");
    let will_retry = detail
        .and_then(|value| value.get("willRetry"))
        .and_then(Value::as_bool)
        == Some(true);
    let summary = if will_retry {
        "Provider retrying".to_string()
    } else if is_claude_retry {
        truncated.clone()
    } else if is_background_move {
        "Moved to background".to_string()
    } else {
        "Runtime warning".to_string()
    };
    let mut payload = serde_json::Map::new();
    payload.insert("message".to_string(), json!(truncated));
    payload.insert("detail".to_string(), json!(truncated));
    if will_retry {
        payload.insert("willRetry".to_string(), json!(true));
    }
    if is_claude_retry || is_background_move {
        if let Some(subtype) = detail_subtype {
            payload.insert("nativeEventType".to_string(), json!(subtype));
        }
    }
    if let Some(detail) = detail {
        payload.insert("data".to_string(), detail.clone());
    }
    (summary, Value::Object(payload))
}

fn claude_runtime_error_activity(message: &str, error_code: Option<&str>) -> Value {
    let sanitized = sanitize_user_facing_error_message(message, "Provider runtime error");
    let truncated = claude_truncate_activity_detail(&sanitized, 500);
    let mut payload = serde_json::Map::new();
    payload.insert("message".to_string(), json!(truncated));
    payload.insert("class".to_string(), json!("provider_error"));
    if let Some(code) = error_code.filter(|code| !code.is_empty()) {
        payload.insert("errorCode".to_string(), json!(code));
    }
    Value::Object(payload)
}

fn append_claude_runtime_warning(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    message: &str,
    detail: Option<&Value>,
) {
    let (summary, payload) = claude_runtime_warning_activity(message, detail);
    let _ = append_activity(
        conn,
        thread_id,
        turn_id,
        "info",
        "runtime.warning",
        &summary,
        &payload,
    );
}

fn append_claude_runtime_error(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    message: &str,
    error_code: Option<&str>,
) {
    let payload = claude_runtime_error_activity(message, error_code);
    let _ = append_activity(
        conn,
        thread_id,
        turn_id,
        "error",
        "runtime.error",
        "Provider runtime error",
        &payload,
    );
}

fn emit_claude_terminal_failure_activity(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    frame: &Value,
    assistant_error: Option<&ClaudeAssistantError>,
    has_pending_interrupt: bool,
) {
    if claude_terminal_result_status(frame, assistant_error, has_pending_interrupt) != "failed" {
        return;
    }
    let message = claude_terminal_error_message(assistant_error, frame);
    if let Some(error) = assistant_error.filter(|error| error.code == "rate_limit") {
        let detail = json!({ "errorCode": error.code });
        append_claude_runtime_warning(
            conn,
            thread_id,
            turn_id,
            &message,
            Some(&detail),
        );
    } else {
        append_claude_runtime_error(
            conn,
            thread_id,
            turn_id,
            &message,
            assistant_error.map(|error| error.code.as_str()),
        );
    }
}

struct ClaudeTurnCompletionDiagnostics<'a> {
    assistant_error: Option<&'a ClaudeAssistantError>,
    failed: bool,
    usage_windows: &'a Value,
    now_ms: i64,
}

/// Completion payload plus upstream `completeTurn` diagnostics: assistant
/// error code/status when attributable and turn-local rate-limit reset
/// metadata on a failed `rate_limit` turn.
fn claude_turn_completed_payload(
    accounting: &mut ClaudeTokenAccounting,
    result: Option<&Value>,
    main_loop_tokens: f64,
    main_loop_cache_read_tokens: f64,
    diagnostics: &ClaudeTurnCompletionDiagnostics<'_>,
) -> Value {
    let mut payload =
        claude_turn_completed_accounting(accounting, result, main_loop_tokens, main_loop_cache_read_tokens);
    let Some(object) = payload.as_object_mut() else {
        return payload;
    };
    if let Some(error) = diagnostics.assistant_error {
        object.insert("errorCode".to_string(), json!(error.code));
        if let Some(http_status) = error.http_status {
            object.insert("httpStatus".to_string(), json!(http_status));
        }
    }
    if diagnostics.failed && diagnostics.assistant_error.is_some_and(|error| error.code == "rate_limit") {
        let reset_at = crate::usage_limit::usage_limit_reset_at(
            diagnostics.usage_windows,
            diagnostics.now_ms,
        );
        object.insert("usageLimit".to_string(), json!({ "resetAt": reset_at }));
    }
    payload
}

/// Whether the live Claude process survives this turn, matching upstream
/// `handleResultMessage`. Only assistant errors listed by
/// `claudeAssistantErrorRequiresProcessRestart` retire the query; completed,
/// interrupted, edge-blocked, and other non-auth failed-result turns leave it
/// reusable. A runtime failure that ends the stream without a result keeps the
/// existing retire behavior.
fn claude_turn_keeps_live_process(
    clean: bool,
    cancelled: bool,
    result_received: bool,
    assistant_error: Option<&ClaudeAssistantError>,
) -> bool {
    if assistant_error.is_some_and(|error| {
        claude_assistant_error_requires_process_restart(&error.code)
    }) {
        return false;
    }
    clean || cancelled || result_received
}

/// A live Claude CLI parked after a clean result. The process owns the SDK
/// session loop, hooks, queued input and control protocol; reusing it avoids
/// the one-shot `--resume` restart cost and preserves native mid-turn input.
struct ParkedClaude {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    reader: ClaudeStdout,
    session_id: Option<String>,
    launch_key: String,
    lifecycle_generation: Option<String>,
    fast_mode_signature: Option<String>,
    last_result_uuid: Option<String>,
    cache_observation: Option<Value>,
    token_accounting: ClaudeTokenAccounting,
    last_known_token_usage: Option<Value>,
    base_permission_mode: Option<String>,
    spawn_permission_mode: String,
    first_turn_spawn_mode_authoritative: bool,
    last_interaction_mode: Option<String>,
    discovery: SharedClaudeSessionDiscovery,
    flag_state: ClaudeFlagState,
    api_model: Option<String>,
    context_usage: ClaudeContextUsageState,
    /// Last background-task snapshot (REPLACE semantics), so only newly
    /// backgrounded work is announced.
    known_background_task_ids: HashSet<String>,
    /// Tasks whose lifecycle already ended; a later background snapshot must
    /// not resurrect them as a "Moved to background" notice.
    terminal_task_ids: HashSet<String>,
    /// Subagent run/task ownership routing, persisted while the live process
    /// is parked so background work from an earlier turn stays on its thread.
    task_state: ClaudeTaskState,
    /// Unrecognized SDK message kinds already logged for this session, so one
    /// unknown kind cannot flood the server log.
    warned_unhandled_sdk_kinds: HashSet<String>,
}

static PARKED: LazyLock<Mutex<HashMap<String, ParkedClaude>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn drop_parked(mut parked: ParkedClaude) {
    let _ = parked.child.kill();
    let _ = parked.child.wait();
}

fn take_parked(thread_id: &str, launch_key: &str) -> Option<ParkedClaude> {
    let parked = PARKED.lock().ok()?.remove(thread_id)?;
    crate::parked_lru::unregister(thread_id);
    if parked.launch_key != launch_key {
        drop_parked(parked);
        return None;
    }
    let mut parked = parked;
    match parked.child.try_wait() {
        Ok(None) => Some(parked),
        _ => {
            drop_parked(parked);
            None
        }
    }
}

/// Latest cache evidence owned by the parked live Claude process for a thread.
/// The observation stays provider-memory-only here, matching upstream's live
/// session service; durable activity history is the orchestration layer's
/// fallback after a restart.
pub fn cache_observation(thread_id: &str) -> Option<Value> {
    let mut dead = false;
    let observation = if let Ok(mut parked_map) = PARKED.lock() {
        match parked_map.get_mut(thread_id) {
            Some(parked) => match parked.child.try_wait() {
                Ok(None) => parked.cache_observation.clone(),
                _ => {
                    dead = true;
                    None
                }
            },
            None => None,
        }
    } else {
        None
    };
    if dead {
        let parked = if let Ok(mut parked_map) = PARKED.lock() {
            parked_map.remove(thread_id)
        } else {
            None
        };
        if let Some(parked) = parked {
            let lifecycle_generation = parked.lifecycle_generation.clone();
            drop_parked(parked);
            crate::parked_lru::unregister(thread_id);
            if let Some(lifecycle_generation) = lifecycle_generation.as_deref()
                && let Ok(conn) = open_state_rw()
            {
                crate::orchestration_engine::provider_session_exited(
                    &conn,
                    thread_id,
                    Some(lifecycle_generation),
                    &iso_now_ms(),
                );
            }
        }
    }
    observation
}

pub fn drop_thread_resources(thread_id: &str) {
    let parked = if let Ok(mut parked_map) = PARKED.lock() {
        parked_map.remove(thread_id)
    } else {
        None
    };
    if let Some(parked) = parked {
        let lifecycle_generation = parked.lifecycle_generation.clone();
        drop_parked(parked);
        crate::parked_lru::unregister(thread_id);
        if let Some(lifecycle_generation) = lifecycle_generation.as_deref()
            && let Ok(conn) = open_state_rw()
        {
            crate::orchestration_engine::provider_session_exited(
                &conn,
                thread_id,
                Some(lifecycle_generation),
                &iso_now_ms(),
            );
        }
    }
}

/// Stop every parked provider process when the host shuts down. Parked
/// processes are in-memory only; leaving them behind would keep provider
/// sessions and local servers alive after Synara can no longer control them.
pub fn drop_all_resources() {
    let parked = if let Ok(mut parked_map) = PARKED.lock() {
        parked_map
            .drain()
            .map(|(_, parked)| parked)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    for parked in parked {
        drop_parked(parked);
    }
}

fn claude_discovery_instance_key(instance_id: Option<&str>) -> &str {
    instance_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("claudeAgent")
}

fn claude_discovery_key(
    instance_id: Option<&str>,
    binary_path: &str,
    home_path: Option<&str>,
    environment_fingerprint: &str,
    cwd: Option<&str>,
) -> String {
    json!({
        "instanceId": claude_discovery_instance_key(instance_id),
        "binaryPath": binary_path,
        "homePath": home_path.unwrap_or(""),
        "environment": environment_fingerprint,
        "cwd": cwd.unwrap_or(""),
    })
    .to_string()
}

fn discovery_matches(
    discovery: &SharedClaudeSessionDiscovery,
    key: &str,
    artifacts_enabled: bool,
    account_only: bool,
) -> Option<ClaudeLiveCommands> {
    let snapshot = discovery.lock().ok()?;
    let key_matches = if account_only {
        snapshot.account_discovery_key == key
    } else {
        snapshot.command_discovery_key == key
    };
    // A thread's own session is authoritative even when Settings changed after
    // it was spawned; borrowed sessions must have the Artifact opt-in a fresh
    // discovery process would get.
    if key_matches && (account_only || snapshot.artifacts_enabled == artifacts_enabled) {
        Some(ClaudeLiveCommands {
            commands: snapshot.commands.clone(),
            init_tool_names: snapshot.init_tool_names.clone(),
            artifacts_enabled: snapshot.artifacts_enabled,
        })
    } else {
        None
    }
}

pub(crate) fn command_discovery_key_for_input(instance_id: Option<&str>, cwd: &str) -> String {
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    claude_discovery_key(
        instance_id,
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        Some(cwd),
    )
}

/// Read the command catalog owned by a live Claude session. A thread-scoped
/// lookup may use only that thread's session (its cwd can legitimately differ);
/// an unscoped lookup may borrow any session with the same launch account/cwd
/// and Artifact opt-in, upstream `listCommands` session reuse.
pub(crate) fn discover_live_commands(
    thread_id: Option<&str>,
    instance_id: Option<&str>,
    cwd: &str,
    enable_artifacts: bool,
) -> Option<ClaudeLiveCommands> {
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    let command_key = claude_discovery_key(
        instance_id,
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        Some(cwd),
    );
    let account_key = claude_discovery_key(
        instance_id,
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        None,
    );

    if let Some(thread_id) = thread_id {
        if let Ok(map) = RUNNING.lock() {
            if let Some(running) = map.get(thread_id) {
                if let Some(found) =
                    discovery_matches(&running.discovery, &account_key, enable_artifacts, true)
                {
                    return Some(found);
                }
            }
        }
        if let Ok(mut parked_map) = PARKED.lock() {
            let mut dead = false;
            let found = match parked_map.get_mut(thread_id) {
                Some(parked) => match parked.child.try_wait() {
                    Ok(None) => {
                        discovery_matches(&parked.discovery, &account_key, enable_artifacts, true)
                    }
                    _ => {
                        dead = true;
                        None
                    }
                },
                None => None,
            };
            if dead {
                if let Some(parked) = parked_map.remove(thread_id) {
                    drop_parked(parked);
                }
            }
            return found;
        }
        return None;
    }

    let running = RUNNING
        .lock()
        .ok()
        .map(|map| {
            map.values()
                .map(|running| running.discovery.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for discovery in running {
        if let Some(found) =
            discovery_matches(&discovery, &command_key, enable_artifacts, false)
        {
            return Some(found);
        }
    }

    let mut dead_threads = Vec::new();
    let mut found = None;
    if let Ok(mut parked_map) = PARKED.lock() {
        for (thread_id, parked) in parked_map.iter_mut() {
            match parked.child.try_wait() {
                Ok(None) => {
                    if found.is_none() {
                        found = discovery_matches(
                            &parked.discovery,
                            &command_key,
                            enable_artifacts,
                            false,
                        );
                    }
                }
                _ => dead_threads.push(thread_id.clone()),
            }
        }
        for thread_id in dead_threads {
            if let Some(parked) = parked_map.remove(&thread_id) {
                drop_parked(parked);
            }
        }
    }
    found
}

pub(crate) fn agent_discovery_key_for_input(instance_id: Option<&str>) -> String {
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    claude_discovery_key(
        instance_id,
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        None,
    )
}

fn discovery_agents(
    discovery: &SharedClaudeSessionDiscovery,
    account_key: &str,
) -> Option<Vec<Value>> {
    let snapshot = discovery.lock().ok()?;
    if snapshot.account_discovery_key != account_key {
        return None;
    }
    snapshot.agents.clone()
}

static CLAUDE_AGENTS_CACHE: LazyLock<Mutex<HashMap<String, Value>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn cached_claude_agents(discovery_key: &str) -> Option<Value> {
    let mut cached = CLAUDE_AGENTS_CACHE.lock().ok()?.get(discovery_key)?.clone();
    cached["cached"] = json!(true);
    Some(cached)
}

fn prime_session_agents_cache(discovery: &SharedClaudeSessionDiscovery) {
    let Ok(snapshot) = discovery.lock() else {
        return;
    };
    if let Some(agents) = snapshot.agents.clone() {
        let result = json!({"agents": agents, "source": "sdk", "cached": false});
        if let Ok(mut cache) = CLAUDE_AGENTS_CACHE.lock() {
            cache.entry(snapshot.account_discovery_key.clone()).or_insert(result);
        }
    }
}

/// Read agent metadata already discovered by live Claude sessions. Upstream
/// `listAgents` never spawns a temporary process: it only samples an existing
/// session for the same account and answers `pending` until that asynchronous
/// read has populated the adapter cache.
pub(crate) fn discover_and_cache_live_agents(account_key: &str) {
    if let Some(agents) = discover_live_agents(account_key) {
        let result = json!({"agents": agents, "source": "sdk", "cached": false});
        if let Ok(mut cache) = CLAUDE_AGENTS_CACHE.lock() {
            cache.entry(account_key.to_string()).or_insert(result);
        }
    }
}

fn discover_live_agents(account_key: &str) -> Option<Vec<Value>> {
    let running = RUNNING
        .lock()
        .ok()
        .map(|map| {
            map.values()
                .map(|running| running.discovery.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for discovery in running {
        if let Some(agents) = discovery_agents(&discovery, account_key) {
            return Some(agents);
        }
    }

    let mut dead_threads = Vec::new();
    let mut found = None;
    if let Ok(mut parked_map) = PARKED.lock() {
        for (thread_id, parked) in parked_map.iter_mut() {
            match parked.child.try_wait() {
                Ok(None) => {
                    if found.is_none() {
                        found = discovery_agents(&parked.discovery, account_key);
                    }
                }
                _ => dead_threads.push(thread_id.clone()),
            }
        }
        for thread_id in dead_threads {
            if let Some(parked) = parked_map.remove(&thread_id) {
                drop_parked(parked);
            }
        }
    }
    found
}

pub fn has_running_turn(thread_id: &str) -> bool {
    let running = RUNNING
        .lock()
        .ok()
        .map(|m| m.contains_key(thread_id))
        .unwrap_or(false);
    if running {
        return true;
    }
    STARTING_CANCEL
        .lock()
        .ok()
        .map(|m| m.contains_key(thread_id))
        .unwrap_or(false)
}

fn write_line(stdin: &Arc<Mutex<ChildStdin>>, value: &Value) -> Result<(), WsErr> {
    let mut stdin = stdin.lock().map_err(|_| err("claude stdin lock"))?;
    stdin
        .write_all(value.to_string().as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|e| err(format!("claude write: {e}")))
}

/// Port of upstream isProviderEdgeBlockedText: Cloudflare can refuse a
/// healthy request with an HTML 403 page; the CLI surfaces only its text.
/// The login itself is fine, so the turn retries instead of failing.
fn is_edge_blocked_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    text.contains("403")
        && (lower.contains("cloudflare")
            || lower.contains("attention required")
            || lower.contains("just a moment"))
}

/// Upstream CLAUDE_EDGE_BLOCK_RETRY_DELAYS_MS = [5s, 15s, 45s]; env override
/// keeps integration tests fast.
fn edge_block_retry_delays_ms() -> Vec<u64> {
    if let Ok(raw) = std::env::var("SYNARA_CLAUDE_EDGE_RETRY_DELAYS_MS") {
        let parsed: Vec<u64> = raw
            .split(',')
            .filter_map(|part| part.trim().parse().ok())
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    vec![5_000, 15_000, 45_000]
}

fn user_message(content: Vec<Value>) -> Value {
    json!({
        "type": "user",
        "session_id": "",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": Value::Null,
    })
}

fn claude_content_blocks(text: &str, attachments: &[Value]) -> Result<Vec<Value>, WsErr> {
    let mut content = Vec::new();
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    let supported = ["image/gif", "image/jpeg", "image/png", "image/webp"];
    let mut projected = Vec::new();
    for attachment in attachments {
        if attachment.get("type").and_then(Value::as_str) != Some("image") {
            projected.push(attachment.clone());
            continue;
        }
        let mime = attachment
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if !supported.contains(&mime.as_str()) {
            projected.push(attachment.clone());
            continue;
        }
        let Some(path) = crate::provider_attachments::resolve_attachment_path(attachment) else {
            return Err(err("invalid attachment id"));
        };
        let bytes = std::fs::read(&path)
            .map_err(|e| err(format!("failed to read attachment file: {e}")))?;
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": mime,
                "data": crate::provider_attachments::base64_encode(&bytes),
            }
        }));
    }
    let file_block =
        crate::provider_attachments::append_file_attachments_prompt_block("", &projected, true);
    if !file_block.is_empty() {
        content.push(json!({"type": "text", "text": file_block}));
    }
    Ok(content)
}

/// Native steering: push the user message into the live streaming-input
/// session. Claude consumes it inside the same agent loop instead of needing
/// an interrupt plus a fresh process.
pub fn steer_turn(thread_id: &str, text: &str) -> bool {
    let (stdin, pending) = match RUNNING.lock() {
        Ok(m) => match m.get(thread_id) {
            Some(rt) => (rt.stdin.clone(), rt.pending_steers.clone()),
            None => return false,
        },
        Err(_) => return false,
    };
    // The uuid makes the CLI report through command_lifecycle when the model
    // reads the steer, exactly as upstream.
    let command_uuid = uuid_v4();
    let mut message = user_message(vec![json!({"type":"text","text":text})]);
    message["uuid"] = json!(command_uuid);
    if write_line(&stdin, &message).is_err() {
        return false;
    }
    if let Ok(mut set) = pending.lock() {
        set.insert(command_uuid);
    }
    // Foreground work already running (a Bash call or a subagent) would hold
    // the steer until it returns; move it aside so the CLI reaches the model
    // request that reads the queued message.
    background_foreground_work(&stdin, None);
    true
}

/// Port of upstream `releaseForegroundWorkForSteer`: the CLI's Ctrl+B as a
/// control request. Without a tool_use_id every foreground task moves; the
/// response is consumed by the stdout loop, so the write is fire-and-forget
/// exactly like upstream's forked effect.
fn background_foreground_work(stdin: &Arc<Mutex<ChildStdin>>, tool_use_id: Option<&str>) {
    let mut request = serde_json::Map::new();
    request.insert("subtype".into(), json!("background_tasks"));
    if let Some(id) = tool_use_id {
        request.insert("tool_use_id".into(), json!(id));
    }
    let message = json!({
        "request_id": format!("bg-{}", uuid_v4()),
        "type": "control_request",
        "request": Value::Object(request),
    });
    let _ = write_line(stdin, &message);
}

/// Interrupt through the CLI control protocol. The response is consumed by
/// the runner's stdout loop; cancellation is therefore best-effort and does
/// not require killing a stateful process.
pub fn cancel_turn(thread_id: &str) {
    // Retain cancellation even when the turn is still starting and has not
    // registered its stdin yet; run_turn shares this flag and checks it before
    // dispatching the prompt.
    if let Ok(map) = STARTING_CANCEL.lock() {
        if let Some(flag) = map.get(thread_id) {
            flag.store(true, Ordering::SeqCst);
        }
    }
    let (stdin, flag) = match RUNNING.lock() {
        Ok(m) => match m.get(thread_id) {
            Some(rt) => (rt.stdin.clone(), rt.cancelled.clone()),
            None => return,
        },
        Err(_) => return,
    };
    flag.store(true, Ordering::SeqCst);
    let request = json!({
        "request_id": format!("interrupt-{}", uuid_v4()),
        "type": "control_request",
        "request": {"subtype": "interrupt"},
    });
    let _ = write_line(&stdin, &request);
}

/// Credential keepalive, ported from upstream `claudeCredentialKeepalive.ts`.
/// Long-lived parked sessions ride the macOS Keychain OAuth token, which
/// lapses after ~8h; the file-based auth check never observes it there. The
/// refresh is delegated to the official CLI itself: `claude auth status`
/// validates and rotates its own Keychain token through its own ACL, so
/// Synara never reads, copies, or replays any credential. Opt-in via
/// SYNARA_CLAUDE_KEEPALIVE=1; interval SYNARA_CLAUDE_KEEPALIVE_MINUTES
/// (default 30). Simplification vs upstream: the Rust port does not yet
/// derive multi-account provider instances, so the default config dir is
/// kept fresh; per-account env arrives with multi-instance support.
pub(crate) fn spawn_credential_keepalive() {
    let enabled = std::env::var("SYNARA_CLAUDE_KEEPALIVE")
        .map(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    if !enabled {
        return;
    }
    let minutes: u64 = std::env::var("SYNARA_CLAUDE_KEEPALIVE_MINUTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|m: &u64| *m > 0)
        .unwrap_or(30);
    std::thread::spawn(move || {
        loop {
            // Run first, then wait: a boot-time refresh costs nothing and covers
            // sessions parked across the 8h boundary right after startup.
            let binary = claude_binary();
            let account_plan = claude_account_plan(None, None);
            let mut command = claude_process_command(&binary, &account_plan, None, None);
            command
                .args(["auth", "status"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let child = command.spawn();
            if let Ok(mut child) = child {
                // Bound the wait at the upstream 20s command timeout; a hung CLI
                // must never wedge the keepalive thread.
                let (tx, rx) = std::sync::mpsc::channel();
                let pid = child.id();
                std::thread::spawn(move || {
                    let _ = child.wait();
                    let _ = tx.send(());
                });
                if rx.recv_timeout(std::time::Duration::from_secs(20)).is_err() {
                    #[cfg(unix)]
                    unsafe {
                        unsafe extern "C" {
                            fn kill(pid: i32, sig: i32) -> i32;
                        }
                        kill(pid as i32, 9);
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = std::process::Command::new("taskkill")
                            .args(["/PID", &pid.to_string(), "/F", "/T"])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                    }
                    eprintln!("claude keepalive: auth status timed out, killed");
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(minutes * 60));
        }
    });
    eprintln!("claude credential keepalive: enabled every {minutes} minute(s)");
}

fn non_empty_binary_path(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
}

fn custom_binary_override(value: Option<&str>) -> Option<String> {
    non_empty_binary_path(value).filter(|path| path != "claude")
}

pub(crate) fn claude_binary_from_settings(
    settings: &Value,
    instance_id: Option<&str>,
    explicit: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> String {
    if let Some(path) = non_empty_binary_path(explicit) {
        return path;
    }
    let instance_binary = crate::provider_instances::resolve_instance(
        settings,
        instance_id,
        Some("claudeAgent"),
    )
    .and_then(|instance| {
        instance
            .config
            .get("binaryPath")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let provider_binary = settings
        .pointer("/providers/claudeAgent/binaryPath")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Settings are the user's explicit launch choice. The CLI environment
    // variables are development/test fallbacks, so they yield to a custom
    // setting but still provide the default command used in harnesses.
    if let Some(path) = custom_binary_override(instance_binary.as_deref()) {
        return path;
    }
    if let Some(path) = custom_binary_override(provider_binary.as_deref()) {
        return path;
    }
    for key in ["SYNARA_CLAUDE_CLI", "CLAUDE_BINARY_PATH"] {
        if let Some(path) = env(key).and_then(|path| non_empty_binary_path(Some(&path))) {
            return path;
        }
    }
    if let Some(path) = non_empty_binary_path(instance_binary.as_deref()) {
        return path;
    }
    if let Some(path) = non_empty_binary_path(provider_binary.as_deref()) {
        return path;
    }
    "claude".to_string()
}

pub(crate) fn claude_binary_for_instance(instance_id: Option<&str>, explicit: Option<&str>) -> String {
    let settings = crate::server_settings::current();
    claude_binary_from_settings(&settings, instance_id, explicit, |key| {
        std::env::var(key).ok()
    })
}

pub(crate) fn claude_binary() -> String {
    claude_binary_for_instance(None, None)
}

pub(crate) fn user_home_dir() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| "/".to_string())
}

fn expanded_claude_home_path(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(|path| crate::claude_environment::expand_account_home_path(path, &user_home_dir()))
}

fn base_permission_mode(runtime_mode: &str) -> Option<&'static str> {
    match runtime_mode {
        "auto" => Some("auto"),
        "full-access" => Some("bypassPermissions"),
        "approval-required" => Some("default"),
        _ => None,
    }
}

fn parse_permission_mode(value: &str) -> Option<&'static str> {
    match value {
        "default" => Some("default"),
        "acceptEdits" => Some("acceptEdits"),
        "bypassPermissions" => Some("bypassPermissions"),
        "plan" => Some("plan"),
        "dontAsk" => Some("dontAsk"),
        _ => None,
    }
}

fn configured_permission_mode(
    runtime_mode: &str,
    provider_permission_mode: Option<&str>,
) -> Option<&'static str> {
    if runtime_mode == "auto" {
        return Some("auto");
    }
    provider_permission_mode
        .and_then(parse_permission_mode)
        .or_else(|| base_permission_mode(runtime_mode))
}

fn spawn_permission_mode(configured_permission_mode: Option<&str>) -> String {
    configured_permission_mode.unwrap_or("default").to_string()
}

fn permission_spawn_args(configured_permission_mode: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(mode) = configured_permission_mode {
        args.push("--permission-mode".to_string());
        args.push(mode.to_string());
        if mode == "bypassPermissions" {
            args.push("--allow-dangerously-skip-permissions".to_string());
        }
    }
    args
}

fn max_thinking_spawn_args(max_thinking_tokens: Option<u64>) -> Vec<String> {
    match max_thinking_tokens {
        Some(0) => vec!["--thinking=disabled".to_string()],
        Some(tokens) => vec![
            "--max-thinking-tokens".to_string(),
            tokens.to_string(),
        ],
        None => Vec::new(),
    }
}

fn desired_permission_mode<'a>(
    interaction_mode: &str,
    base_permission_mode: Option<&'a str>,
    last_interaction_mode: Option<&str>,
) -> Option<&'a str> {
    if interaction_mode == "plan" {
        return Some("plan");
    }
    if base_permission_mode.is_some() || last_interaction_mode == Some("plan") {
        return Some(base_permission_mode.unwrap_or("default"));
    }
    None
}

fn is_claude_compaction_command(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed == "/compact"
        || trimmed
            .strip_prefix("/compact")
            .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
}

fn canonical_environment_key(key: &str) -> String {
    if cfg!(windows) {
        key.to_uppercase()
    } else {
        key.to_string()
    }
}

fn valid_claude_environment_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    key.len() <= 128
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Parse the contract's ProcessEnvRecord shape. Invalid records are ignored
/// rather than partially applied: a partial credential overlay can cross an
/// account boundary while omitting the key that was meant to isolate it.
pub(crate) fn parse_claude_environment(value: &Value) -> Option<Vec<(String, String)>> {
    let object = value.as_object()?;
    if object.len() > 128 {
        return None;
    }
    let mut entries = Vec::with_capacity(object.len());
    for (key, value) in object {
        if !valid_claude_environment_key(key) {
            return None;
        }
        let value = value.as_str()?;
        if value.len() > 8192 {
            return None;
        }
        entries.push((key.clone(), value.to_string()));
    }
    Some(entries)
}

/// Canonicalize one environment overlay. Windows environment names are
/// case-insensitive and upstream normalizes them to uppercase with a
/// deterministic last-wins rule; Unix names remain case-sensitive.
fn normalize_environment_entries(entries: &[(String, String)]) -> Vec<(String, String)> {
    let mut map = std::collections::BTreeMap::<String, (String, String)>::new();
    for (name, value) in entries {
        let canonical = canonical_environment_key(name);
        map.insert(canonical.clone(), (canonical, value.clone()));
    }
    map.into_values().collect()
}

fn environment_value<'a>(entries: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let key = canonical_environment_key(key);
    entries
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.as_str())
}

fn upsert_environment(entries: &mut Vec<(String, String)>, key: &str, value: String) {
    let key = canonical_environment_key(key);
    if let Some((_, existing)) = entries.iter_mut().find(|(name, _)| *name == key) {
        *existing = value;
    } else {
        entries.push((key, value));
    }
}

fn environment_home_path(entries: &[(String, String)]) -> Option<String> {
    let home = environment_value(entries, "HOME")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            if cfg!(windows) {
                environment_value(entries, "USERPROFILE")
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            } else {
                None
            }
        });
    expanded_claude_home_path(home)
}

fn environment_fingerprint(entries: &[(String, String)]) -> String {
    environment_fingerprint_for_presence(entries, true)
}

fn environment_fingerprint_for_presence(
    entries: &[(String, String)],
    environment_present: bool,
) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    environment_present.hash(&mut hasher);
    for (key, value) in entries {
        key.hash(&mut hasher);
        value.hash(&mut hasher);
    }
    format!("{:x}", hasher.finish())
}

#[derive(Clone, Default)]
struct ClaudeAccountPlan {
    environment: Vec<(String, String)>,
    home_path: Option<String>,
    home_overrides: Vec<(String, String)>,
    home_is_isolated: bool,
    account_boundary: bool,
    environment_fingerprint: String,
}

/// Resolve the Claude account boundary for a launch, upstream
/// `buildClaudeInstanceProcessEnv` reduced to process-spawn decisions. The
/// instance environment already contains profileDir/configDir-derived keys
/// in upstream order, so it is both the overlay and the source of an
/// environment-selected home.
fn claude_account_plan(instance_id: Option<&str>, explicit_home: Option<&str>) -> ClaudeAccountPlan {
    claude_account_plan_with_environment(instance_id, explicit_home, None)
}

fn claude_account_plan_with_environment(
    instance_id: Option<&str>,
    explicit_home: Option<&str>,
    explicit_environment: Option<Vec<(String, String)>>,
) -> ClaudeAccountPlan {
    let settings = crate::server_settings::current();
    let Some(instance) =
        crate::provider_instances::resolve_instance(&settings, instance_id, Some("claudeAgent"))
    else {
        return ClaudeAccountPlan::default();
    };
    // `environment` is a shallow provider-option key upstream: a per-turn
    // override replaces the instance overlay instead of merging into it. Even
    // an explicit empty map is an account boundary.
    let has_selected_environment = explicit_environment.is_some() || instance.has_environment;
    let mut environment = normalize_environment_entries(
        &explicit_environment
            .unwrap_or_else(|| crate::provider_instances::instance_start_environment(&instance)),
    );
    let configured_home = expanded_claude_home_path(explicit_home).or_else(|| {
        expanded_claude_home_path(
            crate::provider_instances::instance_home_path(&instance).as_deref(),
        )
    });
    let environment_home = environment_home_path(&environment);
    let needs_isolated_home = configured_home.is_none()
        && environment_home.is_none()
        && (has_selected_environment || !instance.is_default);
    let isolated_home = needs_isolated_home.then(|| {
        crate::claude_environment::isolated_home_path(
            &crate::todo::state_dir(),
            Some(&instance.instance_id),
        )
    });
    let use_macos_config_isolation = cfg!(target_os = "macos") && isolated_home.is_some();
    let home_path = configured_home.clone().or_else(|| environment_home.clone()).or_else(|| {
        if use_macos_config_isolation {
            None
        } else {
            isolated_home.clone()
        }
    });
    if use_macos_config_isolation {
        let isolated = isolated_home.clone().unwrap_or_default();
        upsert_environment(&mut environment, "HOME", user_home_dir());
        if environment_value(&environment, "CLAUDE_CONFIG_DIR").is_none() {
            let config = std::path::Path::new(&isolated)
                .join(".claude")
                .to_string_lossy()
                .into_owned();
            upsert_environment(&mut environment, "CLAUDE_CONFIG_DIR", config);
        }
        if environment_value(&environment, "CLAUDE_SECURESTORAGE_CONFIG_DIR").is_none() {
            let config = environment_value(&environment, "CLAUDE_CONFIG_DIR")
                .unwrap_or_default()
                .to_string();
            upsert_environment(&mut environment, "CLAUDE_SECURESTORAGE_CONFIG_DIR", config);
        }
    }

    let home_from_environment = configured_home.is_none() && environment_home.is_some();
    let mut home_overrides = Vec::new();
    if home_from_environment {
        if let Some(home) = environment_home.clone() {
            home_overrides.push(("HOME".to_string(), home.clone()));
            if cfg!(windows) {
                for key in ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "HOMEDRIVE", "HOMEPATH"] {
                    let Some(value) = environment_value(&environment, key) else {
                        continue;
                    };
                    let value = if key == "USERPROFILE" && !value.trim().is_empty() {
                        crate::claude_environment::expand_account_home_path(value, &user_home_dir())
                    } else {
                        value.to_string()
                    };
                    home_overrides.push((key.to_string(), value));
                }
            }
        }
    }

    let environment_fingerprint =
        environment_fingerprint_for_presence(&environment, has_selected_environment);
    ClaudeAccountPlan {
        account_boundary: home_path.is_some() || isolated_home.is_some() || has_selected_environment,
        home_is_isolated: isolated_home.is_some()
            && home_path.as_deref() == isolated_home.as_deref(),
        environment,
        home_path,
        home_overrides,
        environment_fingerprint,
    }
}

pub fn supports_provider(provider: &str) -> bool {
    provider == "claudeAgent"
}

#[derive(Clone, Default)]
pub struct ClaudeTurnOverrides {
    pub model_selection: Option<Value>,
    pub runtime_mode: Option<String>,
    pub binary_path: Option<String>,
    pub home_path: Option<String>,
    pub interaction_mode: Option<String>,
    pub permission_mode: Option<String>,
    pub max_thinking_tokens: Option<u64>,
    pub enable_artifacts: Option<bool>,
    /// Runtime-only provider environment override. This value is never read
    /// back from durable events with secrets intact; orchestration supplies it
    /// through transient memory or a redacted `{}` isolation marker.
    pub environment: Option<Value>,
}

pub fn start_turn(thread_id: String, message_id: String, text: String, cwd: String) {
    start_turn_with_id(thread_id, message_id, text, cwd, None);
}

/// Starts a turn whose boundary id is chosen by orchestration. Upstream's
/// cache-review compaction uses this so the review can point at the exact
/// compaction turn before the provider accepts it.
pub fn start_turn_with_id(
    thread_id: String,
    message_id: String,
    text: String,
    cwd: String,
    explicit_turn_id: Option<String>,
) {
    start_turn_with_config(
        thread_id,
        message_id,
        text,
        cwd,
        explicit_turn_id,
        ClaudeTurnOverrides::default(),
    );
}

pub fn start_turn_with_config(
    thread_id: String,
    message_id: String,
    text: String,
    cwd: String,
    explicit_turn_id: Option<String>,
    overrides: ClaudeTurnOverrides,
) {
    let text = crate::bots::provider_prompt_text(&thread_id, &message_id, &text);
    let (cancelled, registration) = begin_starting_turn_cancellation(&thread_id);
    std::thread::spawn(move || {
        let _registration = registration;
        if let Err(e) = run_turn(
            &thread_id,
            &message_id,
            &text,
            &cwd,
            explicit_turn_id,
            overrides,
            cancelled,
        ) {
            eprintln!("claude_runner: turn failed for {thread_id}: {}", e.0);
        }
    });
}

fn claude_is_read_only_tool_name(tool_name: &str) -> bool {
    let normalized = tool_name.to_lowercase();
    normalized == "read"
        || normalized.contains("read file")
        || normalized.contains("view")
        || normalized.contains("grep")
        || normalized.contains("glob")
        || normalized.contains("search")
}

/// Upstream `classifyRequestType`: MCP tools always remain generic tool
/// approvals; read-only tools are file reads; otherwise the item type selects
/// command/file-change.
fn claude_permission_request_type(tool_name: &str) -> &'static str {
    if tool_name.starts_with("mcp__") {
        return "tool_approval";
    }
    if claude_is_read_only_tool_name(tool_name) {
        return "file_read_approval";
    }
    match claude_tool_item_type(tool_name) {
        "command_execution" => "command_execution_approval",
        "file_change" => "file_change_approval",
        _ => "tool_approval",
    }
}

fn claude_permission_kind(tool_name: &str) -> &'static str {
    approval_request_kind_from_type(claude_permission_request_type(tool_name)).unwrap_or("tool")
}

fn claude_permission_tool_call_id(request: &Value) -> Option<String> {
    ["tool_use_id", "toolUseId", "toolUseID"]
        .iter()
        .find_map(|key| {
            request
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
}

fn normalize_ask_questions(input: &Value) -> Vec<Value> {
    input
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let header = question
                .get("header")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("Question {}", index + 1));
            let id = question
                .get("header")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("q-{index}"));
            json!({
                "id": id,
                "header": header,
                "question": question.get("question").and_then(Value::as_str).unwrap_or(""),
                "options": question.get("options").cloned().unwrap_or(json!([])),
                "multiSelect": question.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

fn claude_answer_string(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn remap_claude_answers(questions: &[Value], answers: &Value) -> Value {
    let mut remapped = serde_json::Map::new();
    if let Some(object) = answers.as_object() {
        for (key, value) in object {
            remapped.insert(key.clone(), json!(claude_answer_string(value)));
        }
    }
    for question in questions {
        let question_text = question
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("");
        if question_text.is_empty() || remapped.contains_key(question_text) {
            continue;
        }
        for key in [
            question.get("id").and_then(Value::as_str).unwrap_or(""),
            question.get("header").and_then(Value::as_str).unwrap_or(""),
        ] {
            if !key.is_empty() && remapped.contains_key(key) {
                let value = remapped.remove(key).unwrap_or(json!(""));
                remapped.insert(question_text.to_string(), value);
                break;
            }
        }
    }
    Value::Object(remapped)
}

fn handle_can_use_tool(
    stdin: &Arc<Mutex<ChildStdin>>,
    request: &Value,
    request_id: &str,
    thread_id: &str,
    turn_id: &str,
    runtime_mode: &str,
    cancelled: &Arc<AtomicBool>,
) -> Result<(), WsErr> {
    let tool_name = request
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let input = request.get("input").cloned().unwrap_or(json!({}));
    let request_type = claude_permission_request_type(tool_name);
    let request_kind = claude_permission_kind(tool_name);
    let tool_call_id = claude_permission_tool_call_id(request);
    let session_approval_available = request
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .is_some_and(|suggestions| !suggestions.is_empty());
    let detail = truncate_activity_detail(&claude_approval_request_detail(tool_name, &input));
    let respond = |result: Value| -> Result<(), WsErr> {
        write_line(
            stdin,
            &json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request_id,
                    "response": result,
                }
            }),
        )
    };
    if tool_name == "ExitPlanMode" {
        let plan_markdown = input
            .get("plan")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_string);
        if let Some(plan_markdown) = plan_markdown {
            let now = iso_now_ms();
            let plan = json!({
                "id": format!("claude-plan-{request_id}"),
                "turnId": turn_id,
                "planMarkdown": plan_markdown,
                "implementedAt": Value::Null,
                "implementationThreadId": Value::Null,
                "createdAt": now,
                "updatedAt": now,
            });
            let _ = crate::orchestration_engine::upsert_proposed_plan_projection(thread_id, &plan);
            if let Ok(c) = open_state_rw() {
                let _ = append_activity(
                    &c,
                    thread_id,
                    turn_id,
                    "info",
                    "proposed-plan.completed",
                    "Proposed plan completed",
                    &json!({
                        "requestId": request_id,
                        "plan": plan,
                        "providerMethod": "can_use_tool/ExitPlanMode",
                        "providerPayload": redact_sensitive_json_fields(request),
                    }),
                );
            }
        }
        return respond(json!({
            "behavior": "deny",
            "message": "The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.",
        }));
    }

    if tool_name == "AskUserQuestion" {
        if cancelled.load(Ordering::SeqCst) {
            let result = json!({
                "behavior": "deny",
                "message": "User cancelled tool execution.",
            });
            crate::orchestration_engine::write_claimed_interaction_response(
                thread_id,
                "userInput",
                request_id,
                "uncertain",
                || respond(result),
            )?;
            return Ok(());
        }
        let questions = normalize_ask_questions(&input);
        if let Ok(c) = open_state_rw() {
            let _ = c.execute_batch("PRAGMA busy_timeout = 5000;");
            let now = iso_now_ms();
            let lifecycle_generation =
                crate::orchestration_engine::current_provider_lifecycle_generation(&c, thread_id);
            let _ = c.execute(
                "INSERT OR REPLACE INTO projection_pending_interactions \
                 (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, decision, response_command_id, response_requested_at, created_at, resolved_at) \
                 VALUES ('userInput', ?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5, NULL)",
                params![
                    request_id,
                    thread_id,
                    turn_id,
                    lifecycle_generation,
                    now
                ],
            );
            let mut activity_payload = json!({
                "requestId": request_id,
                "questions": questions,
                "providerMethod": "can_use_tool/AskUserQuestion",
                "providerPayload": redact_sensitive_json_fields(request),
            });
            if let Some(generation) = lifecycle_generation.as_deref() {
                activity_payload["lifecycleGeneration"] = json!(generation);
            }
            let _ = append_activity(
                &c,
                thread_id,
                turn_id,
                "info",
                "user-input.requested",
                "User input requested",
                &activity_payload,
            );
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut answers_json: Option<String> = None;
        while answers_json.is_none() {
            if cancelled.load(Ordering::SeqCst) || std::time::Instant::now() >= deadline {
                answers_json = Some("{}".to_string());
                break;
            }
            if let Ok(c) = open_state_rw() {
                match c.query_row(
                    "SELECT decision FROM projection_pending_interactions \
                     WHERE thread_id=?1 AND request_id=?2 AND interaction_kind='userInput'",
                    params![thread_id, request_id],
                    |r| r.get::<_, Option<String>>(0),
                ) {
                    Ok(Some(value)) => answers_json = Some(value),
                    Ok(None) => {}
                    Err(_) => answers_json = Some("{}".to_string()),
                }
            }
            if answers_json.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        let answers = answers_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(json!({}));
        let empty = answers
            .as_object()
            .map(|object| object.is_empty())
            .unwrap_or(true);
        let result = if empty {
            json!({
                "behavior": "deny",
                "message": "User cancelled tool execution.",
            })
        } else {
            json!({
                "behavior": "allow",
                "updatedInput": {
                    "questions": input.get("questions").cloned().unwrap_or(json!([])),
                    "answers": remap_claude_answers(&questions, &answers),
                },
            })
        };
        if let Err(error) = respond(result) {
            let _ = crate::orchestration_engine::journal_claimed_interaction_response_failure(
                thread_id,
                "userInput",
                request_id,
                &error.0,
                "uncertain",
            );
            return Err(error);
        }
        if let Ok(c) = open_state_rw() {
            let _ = append_activity(
                &c,
                thread_id,
                turn_id,
                "info",
                "user-input.resolved",
                "User input resolved",
                &json!({"requestId": request_id, "answers": answers, "cancelled": empty}),
            );
        }
        return Ok(());
    }

    if runtime_mode == "full-access" {
        return respond(json!({"behavior": "allow", "updatedInput": input}));
    }

    let mut lifecycle_generation: Option<String> = None;
    if let Ok(c) = open_state_rw() {
        let _ = c.execute_batch("PRAGMA busy_timeout = 5000;");
        let now = iso_now_ms();
        lifecycle_generation =
            crate::orchestration_engine::current_provider_lifecycle_generation(&c, thread_id);
        let _ = c.execute(
            "INSERT OR REPLACE INTO projection_pending_interactions \
             (interaction_kind, request_id, thread_id, turn_id, lifecycle_generation, status, decision, response_command_id, response_requested_at, created_at, resolved_at) \
             VALUES ('approval', ?1, ?2, ?3, ?4, 'pending', NULL, NULL, NULL, ?5, NULL)",
            params![
                request_id,
                thread_id,
                turn_id,
                lifecycle_generation,
                now
            ],
        );
        let mut args = serde_json::Map::new();
        args.insert("toolName".to_string(), json!(tool_name));
        args.insert("input".to_string(), input.clone());
        args.insert(
            "sessionApprovalAvailable".to_string(),
            json!(session_approval_available),
        );
        if let Some(tool_call_id) = tool_call_id.as_deref() {
            args.insert("toolUseId".to_string(), json!(tool_call_id));
        }
        let presentation =
            requested_mcp_tool_call_presentation(request_type, &Value::Object(args));
        let mut activity_payload = json!({
            "requestId": request_id,
            "requestKind": request_kind,
            "requestType": request_type,
            "toolName": tool_name,
            "detail": detail,
            "providerMethod": "can_use_tool",
            "providerPayload": redact_sensitive_json_fields(request),
            "sessionApprovalAvailable": session_approval_available,
        });
        if let Some(tool_call_id) = tool_call_id.as_deref() {
            activity_payload["toolCallId"] = json!(tool_call_id);
        }
        if let Some(generation) = lifecycle_generation.as_deref() {
            activity_payload["lifecycleGeneration"] = json!(generation);
        }
        for (key, value) in presentation {
            activity_payload[key] = value;
        }
        let _ = append_activity(
            &c,
            thread_id,
            turn_id,
            "approval",
            "approval.requested",
            approval_requested_summary(Some(request_kind)),
            &activity_payload,
        );
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    let mut decision: Option<String> = None;
    while decision.is_none() {
        if cancelled.load(Ordering::SeqCst) || std::time::Instant::now() >= deadline {
            decision = Some("cancel".to_string());
            break;
        }
        if let Ok(c) = open_state_rw() {
            match c.query_row(
                "SELECT decision FROM projection_pending_interactions \
                 WHERE thread_id=?1 AND request_id=?2 AND interaction_kind='approval'",
                params![thread_id, request_id],
                |r| r.get::<_, Option<String>>(0),
            ) {
                Ok(Some(d)) => decision = Some(d),
                Ok(None) => {}
                Err(_) => decision = Some("cancel".to_string()),
            }
        }
        if decision.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    let decision = decision.unwrap_or_else(|| "cancel".to_string());
    let result = if decision == "accept" || decision == "acceptForSession" {
        let mut result = json!({"behavior": "allow", "updatedInput": input});
        if decision == "acceptForSession" {
            if let Some(suggestions) = request.get("permission_suggestions").cloned() {
                result["updatedPermissions"] = suggestions;
            }
        }
        result
    } else {
        json!({
            "behavior": "deny",
            "message": if decision == "cancel" { "User cancelled tool execution." } else { "User declined tool execution." },
        })
    };
    if let Err(error) = respond(result) {
        let _ = crate::orchestration_engine::journal_claimed_interaction_response_failure(
            thread_id,
            "approval",
            request_id,
            &error.0,
            "uncertain",
        );
        return Err(error);
    }
    if let Ok(c) = open_state_rw() {
        let mut payload = json!({
            "requestId": request_id,
            "requestKind": request_kind,
            "requestType": request_type,
            "decision": decision,
        });
        if let Some(tool_call_id) = tool_call_id.as_deref() {
            payload["toolCallId"] = json!(tool_call_id);
        }
        if let Some(generation) = lifecycle_generation.as_deref() {
            payload["lifecycleGeneration"] = json!(generation);
        }
        let _ = append_activity(
            &c,
            thread_id,
            turn_id,
            "approval",
            "approval.resolved",
            "Approval resolved",
            &payload,
        );
    }
    Ok(())
}

fn claude_window_tokens(value: &str) -> Option<i64> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized == "1m" {
        return Some(1_000_000);
    }
    if normalized == "200k" {
        return Some(200_000);
    }
    if let Some(number) = normalized
        .strip_suffix('k')
        .and_then(|v| v.parse::<i64>().ok())
    {
        return Some(number * 1_000);
    }
    if let Some(number) = normalized
        .strip_suffix('m')
        .and_then(|v| v.parse::<i64>().ok())
    {
        return Some(number * 1_000_000);
    }
    normalized.parse::<i64>().ok().filter(|value| *value > 0)
}

const CLAUDE_EMPTY_EFFORTS: &[&str] = &[];
const CLAUDE_BASIC_EFFORTS: &[&str] = &["low", "medium", "high"];
const CLAUDE_XHIGH_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultracode"];
const CLAUDE_EXTENDED_THINKING_EFFORTS: &[&str] =
    &["low", "medium", "high", "max", "ultrathink"];
const CLAUDE_FLAGSHIP_EFFORTS: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultrathink",
    "ultracode",
];

/// Per-model Claude Code capabilities, upstream `MODEL_CAPABILITIES_INDEX`
/// entries for the static `claudeAgent` catalog. Options the CLI would ignore
/// must not reach `--settings`/`applyFlagSettings`: a fast-mode toggle on a
/// Sonnet, or the thinking toggle on a model with adaptive thinking, is a
/// silent no-op upstream and must stay one here.
#[derive(Clone, Copy)]
struct ClaudeModelCapabilities {
    efforts: &'static [&'static str],
    supports_fast_mode: bool,
    supports_thinking_toggle: bool,
    supports_auto_compact_window: bool,
}

const CLAUDE_EMPTY_CAPABILITIES: ClaudeModelCapabilities = ClaudeModelCapabilities {
    efforts: CLAUDE_EMPTY_EFFORTS,
    supports_fast_mode: false,
    supports_thinking_toggle: false,
    supports_auto_compact_window: false,
};

const fn claude_model_capabilities_row(
    efforts: &'static [&'static str],
    supports_fast_mode: bool,
    supports_thinking_toggle: bool,
    supports_auto_compact_window: bool,
) -> ClaudeModelCapabilities {
    ClaudeModelCapabilities {
        efforts,
        supports_fast_mode,
        supports_thinking_toggle,
        supports_auto_compact_window,
    }
}

fn catalog_claude_model_capabilities(slug: &str) -> Option<ClaudeModelCapabilities> {
    let capabilities = match slug {
        "claude-fable-5-2" => {
            claude_model_capabilities_row(CLAUDE_XHIGH_EFFORTS, true, false, true)
        }
        "claude-fable-5-1" | "claude-fable-5" => {
            claude_model_capabilities_row(CLAUDE_XHIGH_EFFORTS, false, false, true)
        }
        // Claude 5's adaptive-thinking models expose xhigh and the Opus fast lane.
        "claude-opus-5-5" | "claude-opus-5" => {
            claude_model_capabilities_row(CLAUDE_XHIGH_EFFORTS, true, false, true)
        }
        "claude-opus-4-8" | "claude-opus-4-7" => {
            claude_model_capabilities_row(CLAUDE_FLAGSHIP_EFFORTS, true, false, true)
        }
        "claude-opus-4-6" => {
            claude_model_capabilities_row(CLAUDE_EXTENDED_THINKING_EFFORTS, true, false, true)
        }
        "claude-opus-4-5" => {
            claude_model_capabilities_row(CLAUDE_BASIC_EFFORTS, false, false, false)
        }
        "claude-sonnet-5-5" | "claude-sonnet-5" | "claude-haiku-5-5" => {
            claude_model_capabilities_row(CLAUDE_XHIGH_EFFORTS, false, false, true)
        }
        "claude-sonnet-4-6" => {
            claude_model_capabilities_row(CLAUDE_EXTENDED_THINKING_EFFORTS, false, false, true)
        }
        // Haiku 4.5 is the one pre-adaptive model with a thinking toggle.
        "claude-haiku-4-5" => {
            claude_model_capabilities_row(CLAUDE_EMPTY_EFFORTS, false, true, false)
        }
        _ => return None,
    };
    Some(capabilities)
}

fn newest_claude_catalog_model(family: &str) -> Option<&'static str> {
    match family {
        "fable" => Some("claude-fable-5-2"),
        "opus" => Some("claude-opus-5-5"),
        "sonnet" => Some("claude-sonnet-5-5"),
        "haiku" => Some("claude-haiku-5-5"),
        _ => None,
    }
}

fn parse_claude_family_version(slug: &str) -> Option<(&str, u32, u32)> {
    let rest = slug.strip_prefix("claude-")?;
    let mut parts = rest.split('-');
    let family = parts.next()?;
    if !matches!(family, "fable" | "opus" | "sonnet" | "haiku") {
        return None;
    }
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().and_then(|value| value.parse::<u32>().ok()).unwrap_or(0);
    if parts.next().is_some() {
        return None;
    }
    Some((family, major, minor))
}

/// Upstream `getModelCapabilities` normalization: strip a `[1m]` context
/// suffix, expand dotted versions and strip a release date, then accept the
/// common family aliases. Catalog entries always win; only an id newer than
/// every catalog model of its family borrows that family's capabilities.
fn normalize_claude_capability_slug(model: Option<&str>) -> Option<String> {
    let mut slug = model?.trim().to_ascii_lowercase();
    if slug.ends_with(']') {
        if let Some(start) = slug.rfind('[') {
            if start > 0 {
                slug.truncate(start);
            }
        }
    }
    if let Some(index) = slug.rfind('-') {
        let tail = &slug[index + 1..];
        if tail.len() == 8 && tail.chars().all(|ch| ch.is_ascii_digit()) {
            slug.truncate(index);
        }
    }
    if slug.starts_with("claude-") {
        slug = slug.replace('.', "-");
    } else if matches!(slug.as_str(), "fable" | "opus" | "sonnet" | "haiku") {
        return newest_claude_catalog_model(&slug).map(str::to_string);
    } else if slug.starts_with("fable-")
        || slug.starts_with("opus-")
        || slug.starts_with("sonnet-")
        || slug.starts_with("haiku-")
    {
        slug = format!("claude-{}", slug.replace('.', "-"));
    }
    Some(slug)
}

fn claude_model_capabilities(model: Option<&str>) -> ClaudeModelCapabilities {
    let Some(slug) = normalize_claude_capability_slug(model) else {
        return CLAUDE_EMPTY_CAPABILITIES;
    };
    if let Some(capabilities) = catalog_claude_model_capabilities(&slug) {
        return capabilities;
    }
    let Some((family, major, minor)) = parse_claude_family_version(&slug) else {
        return CLAUDE_EMPTY_CAPABILITIES;
    };
    let Some(newest) = newest_claude_catalog_model(family) else {
        return CLAUDE_EMPTY_CAPABILITIES;
    };
    let Some((_, newest_major, newest_minor)) = parse_claude_family_version(newest) else {
        return CLAUDE_EMPTY_CAPABILITIES;
    };
    if (major, minor) > (newest_major, newest_minor) {
        catalog_claude_model_capabilities(newest).unwrap_or(CLAUDE_EMPTY_CAPABILITIES)
    } else {
        CLAUDE_EMPTY_CAPABILITIES
    }
}

fn selected_claude_raw_effort(model_selection: &Value) -> Option<&str> {
    model_selection
        .pointer("/options/effort")
        .and_then(Value::as_str)
        .or_else(|| {
            model_selection
                .pointer("/options/reasoningEffort")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
}

fn selected_claude_thinking(model_selection: &Value) -> Option<bool> {
    let capabilities =
        claude_model_capabilities(selected_claude_model(model_selection).as_deref());
    if !capabilities.supports_thinking_toggle {
        return None;
    }
    model_selection
        .pointer("/options/thinking")
        .and_then(Value::as_bool)
}

fn selected_claude_fast_mode(model_selection: &Value) -> bool {
    let capabilities =
        claude_model_capabilities(selected_claude_model(model_selection).as_deref());
    capabilities.supports_fast_mode
        && model_selection
            .pointer("/options/fastMode")
            .and_then(Value::as_bool)
            == Some(true)
}

fn selected_claude_ultracode(model_selection: &Value) -> bool {
    let capabilities =
        claude_model_capabilities(selected_claude_model(model_selection).as_deref());
    selected_claude_raw_effort(model_selection) == Some("ultracode")
        && capabilities.efforts.contains(&"ultracode")
        && capabilities.efforts.contains(&"xhigh")
}

fn selected_claude_settings(model_selection: &Value) -> Value {
    let mut settings = serde_json::Map::new();
    if let Some(thinking) = selected_claude_thinking(model_selection) {
        settings.insert("alwaysThinkingEnabled".to_string(), json!(thinking));
    }
    if selected_claude_fast_mode(model_selection) {
        settings.insert("fastMode".to_string(), json!(true));
    }
    if selected_claude_ultracode(model_selection) {
        settings.insert("ultracode".to_string(), json!(true));
    }
    if let Some(effective_effort) = selected_claude_effort(model_selection) {
        if effective_effort != "max" {
            settings.insert("effortLevel".to_string(), json!(effective_effort));
        }
    }
    let capabilities =
        claude_model_capabilities(selected_claude_model(model_selection).as_deref());
    let window = model_selection
        .pointer("/options/autoCompactWindow")
        .and_then(Value::as_str)
        .or_else(|| {
            model_selection
                .pointer("/options/contextWindow")
                .and_then(Value::as_str)
        });
    if let Some(tokens) = window
        .filter(|_| capabilities.supports_auto_compact_window)
        .and_then(claude_window_tokens)
    {
        settings.insert("autoCompactWindow".to_string(), json!(tokens));
    }
    Value::Object(settings)
}

fn selected_claude_model(model_selection: &Value) -> Option<String> {
    let model = model_selection
        .get("model")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if model.is_empty() {
        return None;
    }
    let context_window = model_selection
        .pointer("/options/autoCompactWindow")
        .and_then(Value::as_str)
        .or_else(|| {
            model_selection
                .pointer("/options/contextWindow")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("");
    let has_suffix =
        model.ends_with(']') && model.rfind('[').is_some_and(|pos| pos < model.len() - 1);
    let capabilities = claude_model_capabilities(Some(model.as_str()));
    if matches!(context_window, "400k" | "1m")
        && capabilities.supports_auto_compact_window
        && !has_suffix
    {
        return Some(format!("{model}[1m]"));
    }
    Some(model)
}

fn positive_json_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number > 0.0)
}

fn nonnegative_json_number_option(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number >= 0.0)
}

fn nonnegative_json_number(value: Option<&Value>) -> f64 {
    nonnegative_json_number_option(value).unwrap_or(0.0)
}

fn json_token_number(value: f64) -> Value {
    if value.fract() == 0.0 && value >= 0.0 && value <= i64::MAX as f64 {
        json!(value as i64)
    } else {
        serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

fn claude_model_suffix_context_window(model: Option<&str>) -> Option<f64> {
    let model = model?.trim();
    if !model.ends_with(']') {
        return None;
    }
    let start = model[..model.len().saturating_sub(1)].rfind('[')?;
    claude_window_tokens(&model[start + 1..model.len() - 1]).map(|tokens| tokens as f64)
}

/// Bootstrap model context capacity, upstream
/// `resolveClaudeApiModelIdContextWindowMaxTokens`. The live
/// `getContextUsage` `rawMaxTokens` response takes precedence once observed.
fn resolve_claude_model_context_window(model: Option<&str>) -> Option<f64> {
    let model = model?.trim();
    if model.is_empty() {
        return None;
    }
    if let Some(suffix) = claude_model_suffix_context_window(Some(model)) {
        return Some(suffix);
    }
    let slug = normalize_claude_capability_slug(Some(model))?;
    // Opus/Sonnet 4.6 need the [1m] opt-in before extended capacity applies.
    if matches!(slug.as_str(), "claude-opus-4-6" | "claude-sonnet-4-6") {
        return Some(200_000.0);
    }
    let capabilities = claude_model_capabilities(Some(model));
    if capabilities.supports_auto_compact_window {
        return Some(1_000_000.0);
    }
    if matches!(slug.as_str(), "claude-opus-4-5" | "claude-haiku-4-5") {
        return Some(200_000.0);
    }
    None
}

fn resolve_effective_claude_context_window(
    reported_context_window: Option<f64>,
    last_known_context_window: Option<f64>,
) -> Option<f64> {
    match (reported_context_window, last_known_context_window) {
        (Some(reported), Some(last_known)) => Some(reported.max(last_known)),
        (reported, last_known) => reported.or(last_known),
    }
}

fn max_context_window_from_model_usage(model_usage: Option<&Value>) -> Option<f64> {
    model_usage
        .and_then(Value::as_object)?
        .values()
        .filter_map(|usage| positive_json_number(usage.get("contextWindow")))
        .reduce(f64::max)
}

#[cfg(test)]
fn effective_claude_context_budget(
    model_usage: Option<&Value>,
    selected_settings: &Value,
    selected_model: Option<&str>,
) -> f64 {
    let mut state = ClaudeContextUsageState::initial(selected_model, selected_settings);
    state.observe_result_context_window(model_usage);
    state.effective_budget(selected_settings, selected_model)
}

fn context_window_configured_payload(selected_settings: &Value) -> Value {
    if let Some(max_tokens) = positive_json_number(selected_settings.get("autoCompactWindow")) {
        json!({"maxTokens": json_token_number(max_tokens)})
    } else {
        json!({"cleared": true})
    }
}

const CLAUDE_DEFAULT_CONTEXT_WINDOW_TOKENS: f64 = 200_000.0;
const CLAUDE_CONTEXT_WARNING_RATIO: f64 = 0.8;
const CLAUDE_UNCACHED_INGESTION_WARNING_TOKENS: f64 = 50_000.0;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ClaudeContextUsageWarning {
    key: &'static str,
    message: String,
}

struct ClaudeContextUsageWarningDecisions {
    first: ClaudeContextUsageWarning,
    second: Option<ClaudeContextUsageWarning>,
}

fn finite_claude_token_count_or_zero(value: Option<&Value>) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
}

fn claude_prompt_tokens_from_raw_usage(usage: &serde_json::Map<String, Value>) -> f64 {
    finite_claude_token_count_or_zero(usage.get("input_tokens"))
        + finite_claude_token_count_or_zero(usage.get("cache_creation_input_tokens"))
        + finite_claude_token_count_or_zero(usage.get("cache_read_input_tokens"))
}

fn format_approx_claude_tokens(tokens: f64) -> String {
    if tokens >= 1_000.0 {
        format!("~{}k", (tokens / 1_000.0).round())
    } else {
        format!("{}", tokens.round())
    }
}

fn decide_claude_context_usage_warnings(
    raw_usage: &serde_json::Map<String, Value>,
    context_budget: Option<f64>,
    emitted_warnings: &HashSet<String>,
) -> Option<ClaudeContextUsageWarningDecisions> {
    let prompt_tokens = claude_prompt_tokens_from_raw_usage(raw_usage);
    if prompt_tokens <= 0.0 {
        return None;
    }

    let cached_read_tokens =
        finite_claude_token_count_or_zero(raw_usage.get("cache_read_input_tokens"));
    let uncached_tokens = (prompt_tokens - cached_read_tokens).max(0.0);
    let composition = if cached_read_tokens > 0.0 {
        format!(
            " ({} cached reads, {} new/cache-write)",
            format_approx_claude_tokens(cached_read_tokens),
            format_approx_claude_tokens(uncached_tokens)
        )
    } else {
        String::new()
    };
    let cache_write_tokens =
        finite_claude_token_count_or_zero(raw_usage.get("cache_creation_input_tokens"));
    let fresh_input_tokens =
        finite_claude_token_count_or_zero(raw_usage.get("input_tokens")).max(0.0);
    let mut first: Option<ClaudeContextUsageWarning> = None;

    if fresh_input_tokens > CLAUDE_UNCACHED_INGESTION_WARNING_TOKENS
        && !emitted_warnings.contains("uncached-ingestion")
    {
        first = Some(ClaudeContextUsageWarning {
            key: "uncached-ingestion",
            message: format!(
                "Claude reported {} input tokens outside cache in one request, plus {} cache writes and {} cache reads. Input includes instructions, tool definitions, history and the current message; it is not a system-prompt measurement.",
                format_approx_claude_tokens(fresh_input_tokens),
                format_approx_claude_tokens(cache_write_tokens),
                format_approx_claude_tokens(cached_read_tokens)
            ),
        });
    }

    let effective_context_budget =
        context_budget.unwrap_or(CLAUDE_DEFAULT_CONTEXT_WINDOW_TOKENS);
    if prompt_tokens > effective_context_budget * CLAUDE_CONTEXT_WARNING_RATIO
        && !emitted_warnings.contains("near-window")
    {
        let warning = ClaudeContextUsageWarning {
            key: "near-window",
            message: format!(
                "Claude context is above 80% of the {}k auto-compact budget ({} logical prompt tokens{}). Consider compacting or starting a fresh thread; cached reads cost less than fresh input.",
                (effective_context_budget / 1_000.0).round(),
                format_approx_claude_tokens(prompt_tokens),
                composition
            ),
        };
        if let Some(first) = first {
            return Some(ClaudeContextUsageWarningDecisions {
                first,
                second: Some(warning),
            });
        }
        return Some(ClaudeContextUsageWarningDecisions {
            first: warning,
            second: None,
        });
    }

    if prompt_tokens > CLAUDE_DEFAULT_CONTEXT_WINDOW_TOKENS
        && !emitted_warnings.contains("large-prompt")
    {
        let warning = ClaudeContextUsageWarning {
            key: "large-prompt",
            message: format!(
                "Claude is processing {} logical prompt tokens per request{}. Large active contexts can consume usage faster; cached reads cost less than fresh input.",
                format_approx_claude_tokens(prompt_tokens),
                composition
            ),
        };
        if let Some(first) = first {
            return Some(ClaudeContextUsageWarningDecisions {
                first,
                second: Some(warning),
            });
        }
        return Some(ClaudeContextUsageWarningDecisions {
            first: warning,
            second: None,
        });
    }

    first.map(|first| ClaudeContextUsageWarningDecisions {
        first,
        second: None,
    })
}

fn emit_claude_context_usage_warnings(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    emitted_warnings: &mut HashSet<String>,
    raw_usage: &serde_json::Map<String, Value>,
    context_budget: Option<f64>,
) {
    let Some(decisions) =
        decide_claude_context_usage_warnings(raw_usage, context_budget, emitted_warnings)
    else {
        return;
    };
    for warning in [Some(decisions.first), decisions.second]
        .into_iter()
        .flatten()
    {
        emitted_warnings.insert(warning.key.to_string());
        if warning.key == "uncached-ingestion" {
            eprintln!(
                "claude.context.uncached_ingestion thread={thread_id} message={}",
                warning.message
            );
            continue;
        }
        append_claude_runtime_warning(conn, thread_id, turn_id, &warning.message, None);
    }
}

fn normalize_claude_context_usage(usage: Option<&Value>, max_tokens: f64) -> Option<Value> {
    let usage = usage?.as_object()?;
    let count = |key: &str| nonnegative_json_number(usage.get(key));
    let input_tokens = count("input_tokens")
        + count("cache_creation_input_tokens")
        + count("cache_read_input_tokens");
    let output_tokens = count("output_tokens");
    let explicit_total = positive_json_number(usage.get("total_tokens"));
    let total_processed = explicit_total.or_else(|| {
        let derived = input_tokens + output_tokens;
        (derived > 0.0).then_some(derived)
    })?;
    if total_processed <= 0.0 {
        return None;
    }
    let used_tokens = total_processed.min(max_tokens);
    let mut payload = serde_json::Map::new();
    payload.insert("usedTokens".to_string(), json_token_number(used_tokens));
    payload.insert("lastUsedTokens".to_string(), json_token_number(used_tokens));
    if total_processed > used_tokens {
        payload.insert(
            "totalProcessedTokens".to_string(),
            json_token_number(total_processed),
        );
    }
    if input_tokens > 0.0 {
        payload.insert("inputTokens".to_string(), json_token_number(input_tokens));
    }
    if output_tokens > 0.0 {
        payload.insert("outputTokens".to_string(), json_token_number(output_tokens));
    }
    payload.insert("maxTokens".to_string(), json_token_number(max_tokens));
    if let Some(tool_uses) = nonnegative_json_number_option(usage.get("tool_uses")) {
        payload.insert("toolUses".to_string(), json_token_number(tool_uses));
    }
    if let Some(duration_ms) = nonnegative_json_number_option(usage.get("duration_ms")) {
        payload.insert("durationMs".to_string(), json_token_number(duration_ms));
    }
    Some(Value::Object(payload))
}

/// Port of upstream `snapshotFromClaudeContextUsage`: the live SDK control
/// response is the authoritative context meter, preferring the resolved
/// auto-compact threshold over the nominal window.
fn snapshot_from_claude_context_usage(
    usage: &Value,
    total_processed_tokens: Option<f64>,
) -> Option<Value> {
    let usage = usage.as_object()?;
    let used_tokens = usage
        .get("totalTokens")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())?
        .max(0.0)
        .round();
    let effective_max_tokens = positive_json_number(usage.get("autoCompactThreshold"))
        .or_else(|| positive_json_number(usage.get("maxTokens")))
        .or_else(|| positive_json_number(usage.get("rawMaxTokens")));
    let raw_api_usage = usage.get("apiUsage").and_then(Value::as_object);
    let raw_count = |key: &str| -> f64 {
        raw_api_usage
            .and_then(|api| api.get(key))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
    };
    let input_tokens = (raw_count("input_tokens")
        + raw_count("cache_creation_input_tokens")
        + raw_count("cache_read_input_tokens"))
    .max(0.0)
    .round();
    let cached_input_tokens = raw_count("cache_read_input_tokens").max(0.0).round();
    let output_tokens = raw_count("output_tokens").max(0.0).round();
    let mut payload = serde_json::Map::new();
    payload.insert(
        "usedTokens".to_string(),
        json_token_number(match effective_max_tokens {
            Some(max_tokens) => used_tokens.min(max_tokens),
            None => used_tokens,
        }),
    );
    payload.insert("lastUsedTokens".to_string(), json_token_number(used_tokens));
    if let Some(max_tokens) = effective_max_tokens {
        payload.insert("maxTokens".to_string(), json_token_number(max_tokens));
        payload.insert(
            "usedPercent".to_string(),
            json_token_number((used_tokens / max_tokens * 100.0).min(100.0)),
        );
    }
    if let Some(total) = total_processed_tokens.filter(|total| *total > used_tokens) {
        payload.insert("totalProcessedTokens".to_string(), json_token_number(total));
    }
    if input_tokens > 0.0 {
        payload.insert("inputTokens".to_string(), json_token_number(input_tokens));
        payload.insert("lastInputTokens".to_string(), json_token_number(input_tokens));
    }
    if cached_input_tokens > 0.0 {
        payload.insert(
            "cachedInputTokens".to_string(),
            json_token_number(cached_input_tokens),
        );
        payload.insert(
            "lastCachedInputTokens".to_string(),
            json_token_number(cached_input_tokens),
        );
    }
    if output_tokens > 0.0 {
        payload.insert("outputTokens".to_string(), json_token_number(output_tokens));
        payload.insert("lastOutputTokens".to_string(), json_token_number(output_tokens));
    }
    if let Some(compacts) = usage.get("isAutoCompactEnabled").and_then(Value::as_bool) {
        payload.insert("compactsAutomatically".to_string(), json!(compacts));
    }
    Some(Value::Object(payload))
}

/// Mirrors the runtime activity projection filter: an empty live snapshot
/// must not replace a usable result-derived usage row.
fn context_window_usage_is_reportable(payload: &Value) -> bool {
    let positive = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_f64)
            .is_some_and(|value| value.is_finite() && value > 0.0)
    };
    positive("usedTokens")
        || payload
            .get("usedPercent")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        || payload
            .get("maxTokens")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
        || positive("totalProcessedTokens")
}

fn without_processed_token_total(mut snapshot: Value) -> Value {
    if let Some(object) = snapshot.as_object_mut() {
        object.remove("totalProcessedTokens");
    }
    snapshot
}

fn without_claude_cache(mut snapshot: Value) -> Value {
    if let Some(object) = snapshot.as_object_mut() {
        object.remove("claudeCache");
    }
    snapshot
}

fn with_processed_token_total(mut snapshot: Value, total: f64) -> Value {
    if let Some(object) = snapshot.as_object_mut() {
        object.insert("totalProcessedTokens".to_string(), json_token_number(total));
    }
    snapshot
}

/// Port of upstream `mergeClaudeTokenUsageSnapshot`: keep the live context
/// size from `previous` while lifting the cumulative processed-total estimate
/// from the result/accumulated snapshot. Clamping applies to every context
/// field; the processed total is monotonic across the merge.
fn merge_claude_token_usage_snapshot(
    previous: &Value,
    accumulated: Option<&Value>,
    context_window: Option<f64>,
) -> Value {
    let max_tokens = context_window.filter(|value| value.is_finite() && *value > 0.0);
    let previous_used_tokens = previous
        .get("usedTokens")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);
    let used_tokens = match max_tokens {
        Some(max_tokens) => previous_used_tokens.min(max_tokens),
        None => previous_used_tokens,
    };
    let last_used_tokens = match previous.get("lastUsedTokens").and_then(Value::as_f64) {
        Some(value) if value.is_finite() => match max_tokens {
            Some(max_tokens) => value.min(max_tokens),
            None => value,
        },
        _ => used_tokens,
    };
    let previous_total = previous
        .get("totalProcessedTokens")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .unwrap_or(previous_used_tokens);
    let accumulated_total = accumulated
        .and_then(|snapshot| {
            snapshot
                .get("totalProcessedTokens")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .or_else(|| {
                    snapshot
                        .get("usedTokens")
                        .and_then(Value::as_f64)
                        .filter(|value| value.is_finite())
                })
        })
        .unwrap_or(0.0);
    let total_processed_tokens = previous_total
        .max(accumulated_total)
        .max(used_tokens);

    let mut merged = previous.as_object().cloned().unwrap_or_default();
    merged.insert("usedTokens".to_string(), json_token_number(used_tokens));
    merged.insert(
        "lastUsedTokens".to_string(),
        json_token_number(last_used_tokens),
    );
    if let Some(max_tokens) = max_tokens {
        merged.insert("maxTokens".to_string(), json_token_number(max_tokens));
    }
    if total_processed_tokens > used_tokens {
        merged.insert(
            "totalProcessedTokens".to_string(),
            json_token_number(total_processed_tokens),
        );
    } else {
        merged.remove("totalProcessedTokens");
    }
    Value::Object(merged)
}

/// Port of upstream `claudeResultLegUsage`: what one SDK result reports for
/// its main loop. A zeroed usage block is an explicit zero rather than unknown.
struct ClaudeResultLeg {
    snapshot: Option<Value>,
    processed_tokens: Option<f64>,
    cache_read_tokens: Option<f64>,
}

/// Port of upstream `lastResultUuid` in `handleResultMessage`: store the frame's
/// uuid and report whether it replays the previously handled result. A missing
/// or empty uuid never dedupes but still replaces the stored identity, matching
/// the upstream truthiness test plus unconditional assignment.
fn is_duplicate_result_uuid(last_result_uuid: &mut Option<String>, uuid: Option<&str>) -> bool {
    if uuid.is_some_and(|uuid| !uuid.is_empty()) && last_result_uuid.as_deref() == uuid {
        return true;
    }
    *last_result_uuid = uuid.map(str::to_string);
    false
}

fn claude_result_leg_usage(usage: Option<&Value>, max_tokens: f64) -> ClaudeResultLeg {
    let snapshot = normalize_claude_context_usage(usage, max_tokens);
    let reported_zero_usage = usage.and_then(Value::as_object).is_some_and(|object| {
        object.get("input_tokens").and_then(Value::as_f64) == Some(0.0)
            && object.get("output_tokens").and_then(Value::as_f64) == Some(0.0)
            && object
                .get("cache_creation_input_tokens")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                == 0.0
            && object
                .get("cache_read_input_tokens")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                == 0.0
    });
    let processed_tokens = snapshot
        .as_ref()
        .and_then(|payload| {
            payload
                .get("totalProcessedTokens")
                .and_then(Value::as_f64)
                .or_else(|| payload.get("usedTokens").and_then(Value::as_f64))
        })
        .or_else(|| reported_zero_usage.then_some(0.0));
    let cache_read_tokens = if snapshot.is_some() {
        usage
            .and_then(|usage| usage.get("cache_read_input_tokens"))
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .map(|value| value.max(0.0).round())
    } else {
        None
    };
    ClaudeResultLeg {
        snapshot,
        processed_tokens,
        cache_read_tokens,
    }
}

/// Port of upstream completeTurn's usage-snapshot assembly. Context size comes
/// from the live/last-known snapshot (merged with the result estimate), while
/// accounting uses the reconciled cumulative total and carries the cache
/// observation plus `tokenAccountingVersion: 1`.
fn build_claude_turn_usage_snapshot(
    token_usage_state: &str,
    baseline_known: bool,
    total_processed_tokens: Option<f64>,
    result_snapshot: Option<&Value>,
    last_known_token_usage: Option<&Value>,
    live_context_usage: Option<&Value>,
    context_window: Option<f64>,
    cache_observation: Option<&Value>,
) -> Option<Value> {
    let accounted_accumulated = result_snapshot.map(|snapshot| {
        if baseline_known {
            if let Some(total) = total_processed_tokens {
                return with_processed_token_total(snapshot.clone(), total);
            }
        }
        without_processed_token_total(snapshot.clone())
    });
    let live_snapshot = live_context_usage
        .and_then(|usage| {
            snapshot_from_claude_context_usage(
                usage,
                if baseline_known {
                    total_processed_tokens
                } else {
                    None
                },
            )
        })
        .filter(context_window_usage_is_reportable);
    let last_good_usage =
        live_snapshot.or_else(|| last_known_token_usage.cloned());
    let merged = if token_usage_state != "current" {
        if baseline_known && total_processed_tokens.is_some() {
            Some(json!({"usedTokens": 0}))
        } else {
            None
        }
    } else if !baseline_known {
        last_good_usage.or(accounted_accumulated)
    } else if let Some(last_good_usage) = last_good_usage {
        Some(merge_claude_token_usage_snapshot(
            &last_good_usage,
            accounted_accumulated.as_ref(),
            context_window,
        ))
    } else {
        accounted_accumulated
    };
    merged.map(|merged| {
        let mut snapshot = without_processed_token_total(merged);
        if let Some(object) = snapshot.as_object_mut() {
            if let Some(cache) = cache_observation {
                object.insert("claudeCache".to_string(), cache.clone());
            }
            object.insert("tokenAccountingVersion".to_string(), json!(1));
            if baseline_known {
                if let Some(total) = total_processed_tokens {
                    object.insert(
                        "totalProcessedTokens".to_string(),
                        json_token_number(total),
                    );
                }
            }
        }
        snapshot
    })
}

fn rounded_token_count(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite() && *number >= 0.0)
        .map(f64::round)
}

fn json_string_field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a str> {
    value
        .and_then(|value| value.get(key))
        .and_then(Value::as_str)
}

fn observed_claude_cache_ttl(usage: &serde_json::Map<String, Value>) -> Option<f64> {
    let creation = usage.get("cache_creation").and_then(Value::as_object)?;
    // A short-lived tail does not expire a longer-lived prefix.
    if rounded_token_count(creation.get("ephemeral_1h_input_tokens")).unwrap_or(0.0) > 0.0 {
        return Some(3_600.0);
    }
    if rounded_token_count(creation.get("ephemeral_5m_input_tokens")).unwrap_or(0.0) > 0.0 {
        return Some(300.0);
    }
    None
}

/// Model changes invalidate an otherwise fresh cache prefix, upstream
/// `claudeCacheForModel`: retain the evidence but downgrade it to a local
/// likely-expired estimate and drop the now-stale price estimate.
fn claude_cache_for_model(observation: Option<Value>, model: Option<&str>) -> Option<Value> {
    let mut observation = observation?;
    let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) else {
        return Some(observation);
    };
    let observed_model = observation.get("model").and_then(Value::as_str);
    if observed_model.is_none() || observed_model == Some(model) {
        return Some(observation);
    }
    if let Some(object) = observation.as_object_mut() {
        object.remove("estimatedCacheWriteUsd");
        object.insert("state".to_string(), json!("likely-expired"));
        object.insert("source".to_string(), json!("local-estimate"));
    }
    Some(observation)
}

fn claude_cache_observation(
    model: Option<&str>,
    session_id: Option<&str>,
    process_id: Option<&str>,
    assistant_message_id: Option<&str>,
    assistant_usage: Option<&Value>,
    cache_reference_at: Option<&str>,
    previous: Option<&Value>,
) -> Option<Value> {
    let usage = assistant_usage?.as_object()?;
    let message_id = assistant_message_id
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let input_tokens = rounded_token_count(usage.get("input_tokens"));
    let cache_read_input_tokens = rounded_token_count(usage.get("cache_read_input_tokens"));
    let cache_creation_input_tokens = rounded_token_count(usage.get("cache_creation_input_tokens"));
    let output_tokens = rounded_token_count(usage.get("output_tokens"));
    let model = model.map(str::trim).filter(|value| !value.is_empty());
    let session_id = session_id.map(str::trim).filter(|value| !value.is_empty());
    let previous_model = json_string_field(previous, "model");
    let previous_session_id = json_string_field(previous, "nativeSessionId");
    let same_identity = previous.is_some()
        && previous_session_id == session_id
        && previous_model == model;
    let observed_ttl = observed_claude_cache_ttl(usage);
    let previous_request = previous.filter(|previous| {
        same_identity
            && json_string_field(
                previous.get("lastRequest"),
                "messageId",
            ) == Some(message_id)
    });
    let retained_lifetime = previous.filter(|previous| {
        same_identity
            && (previous_request.is_some()
                || cache_read_input_tokens.unwrap_or(0.0) > 0.0
                || observed_ttl.is_none())
    });
    let creation = usage.get("cache_creation").and_then(Value::as_object);
    let mut lifetimes = Vec::new();
    if let Some(ttl) = observed_ttl {
        lifetimes.push(ttl);
    }
    if creation.is_some_and(|creation| {
        rounded_token_count(creation.get("ephemeral_5m_input_tokens")).unwrap_or(0.0) > 0.0
    }) {
        lifetimes.push(300.0);
    }
    if let Some(ttl) = retained_lifetime
        .and_then(|previous| previous.get("ttlSeconds"))
        .and_then(Value::as_f64)
        .filter(|ttl| ttl.is_finite() && *ttl > 0.0)
    {
        lifetimes.push(ttl);
        if let Some(partial) = retained_lifetime
            .and_then(|previous| previous.get("partialTtlSeconds"))
            .and_then(Value::as_f64)
            .filter(|ttl| ttl.is_finite() && *ttl > 0.0)
        {
            lifetimes.push(partial);
        }
    }
    let ttl_seconds = lifetimes.iter().copied().reduce(f64::max);
    let partial_ttl_seconds = lifetimes.iter().copied().reduce(f64::min).filter(|partial| {
        ttl_seconds.is_some_and(|ttl| (*partial - ttl).abs() > f64::EPSILON)
    });
    let counts = [
        input_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
        output_tokens,
    ];
    let context_tokens = if counts.iter().all(Option::is_some) {
        Some(counts.iter().flatten().sum::<f64>())
    } else {
        None
    };
    let cached = cache_read_input_tokens.unwrap_or(0.0) + cache_creation_input_tokens.unwrap_or(0.0)
        > 0.0;
    let observed_at = iso_now_ms();
    let cache_reference_at = if let Some(previous) = previous_request {
        json_string_field(Some(previous), "cacheReferenceAt")
            .or_else(|| json_string_field(Some(previous), "observedAt"))
            .unwrap_or(observed_at.as_str())
            .to_string()
    } else {
        cache_reference_at
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(observed_at.as_str())
            .to_string()
    };

    let mut cache = serde_json::Map::new();
    if let Some(session_id) = session_id {
        cache.insert("nativeSessionId".to_string(), json!(session_id));
    }
    if let Some(model) = model {
        cache.insert("model".to_string(), json!(model));
    }
    if let Some(process_id) = process_id.map(str::trim).filter(|value| !value.is_empty()) {
        cache.insert("processId".to_string(), json!(process_id));
    }
    cache.insert("observedAt".to_string(), json!(observed_at.clone()));
    cache.insert("lastResponseAt".to_string(), json!(observed_at));
    cache.insert("cacheReferenceAt".to_string(), json!(cache_reference_at));
    if let Some(context_tokens) = context_tokens {
        cache.insert("contextTokens".to_string(), json_token_number(context_tokens));
    }
    if cached {
        if let Some(ttl_seconds) = ttl_seconds {
            cache.insert("ttlSeconds".to_string(), json_token_number(ttl_seconds));
        }
        if let Some(partial_ttl_seconds) = partial_ttl_seconds {
            cache.insert(
                "partialTtlSeconds".to_string(),
                json_token_number(partial_ttl_seconds),
            );
        }
    }
    cache.insert(
        "state".to_string(),
        json!(if cached { "likely-warm" } else { "unknown" }),
    );
    cache.insert("source".to_string(), json!("request-usage"));

    let mut last_request = serde_json::Map::new();
    last_request.insert("messageId".to_string(), json!(message_id));
    for (value, key) in [
        (input_tokens, "inputTokens"),
        (cache_read_input_tokens, "cacheReadInputTokens"),
        (cache_creation_input_tokens, "cacheCreationInputTokens"),
    ] {
        if let Some(value) = value {
            last_request.insert(key.to_string(), json_token_number(value));
        }
    }
    cache.insert("lastRequest".to_string(), Value::Object(last_request));
    Some(Value::Object(cache))
}

fn claude_usage_is_current_after_compaction(
    token_usage_state: &mut &'static str,
    compaction_message_id: &mut Option<String>,
    latest_message_id: &Option<String>,
) -> bool {
    if *token_usage_state == "skip-compaction-call" {
        *compaction_message_id = latest_message_id.clone();
        *token_usage_state = "awaiting-fresh-assistant";
        return false;
    }
    if *token_usage_state == "awaiting-fresh-assistant" {
        if compaction_message_id.is_some() && *compaction_message_id != *latest_message_id {
            *token_usage_state = "current";
            return true;
        }
        return false;
    }
    true
}

fn append_context_window_payload_activity(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    mut payload: Value,
    claude_cache: Option<&Value>,
) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    object.insert("provider".to_string(), json!("claudeAgent"));
    object.insert("tokenAccountingVersion".to_string(), json!(1));
    if let Some(claude_cache) = claude_cache {
        object.insert("claudeCache".to_string(), claude_cache.clone());
    }
    let _ = append_activity(
        conn,
        thread_id,
        turn_id,
        "info",
        "context-window.updated",
        "Context window updated",
        &payload,
    );
}

fn selected_claude_effort(model_selection: &Value) -> Option<String> {
    let capabilities =
        claude_model_capabilities(selected_claude_model(model_selection).as_deref());
    let effort = selected_claude_raw_effort(model_selection)?;
    // `max` is spawn-fixed and the CLI validates it; upstream keeps it even when
    // the static catalog omits it because no live capabilities were discovered.
    if effort != "max" && !capabilities.efforts.contains(&effort) {
        return None;
    }
    match effort {
        "ultracode" => Some("xhigh".to_string()),
        "ultrathink" => None,
        other => Some(other.to_string()),
    }
}

fn selected_claude_flag_state(model_selection: &Value) -> ClaudeFlagState {
    ClaudeFlagState {
        always_thinking_enabled: selected_claude_thinking(model_selection),
        effort: selected_claude_effort(model_selection),
        ultracode: selected_claude_ultracode(model_selection),
        fast_mode: selected_claude_fast_mode(model_selection),
    }
}

fn spawn_fixed_claude_settings(settings: &Value) -> Value {
    let mut fixed = serde_json::Map::new();
    if let Some(object) = settings.as_object() {
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "alwaysThinkingEnabled" | "effortLevel" | "fastMode" | "ultracode"
            ) {
                fixed.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(fixed)
}

fn claude_flag_settings_updates(
    current: &ClaudeFlagState,
    requested: &ClaudeFlagState,
) -> (Option<Value>, Option<Value>) {
    let thinking = if current.always_thinking_enabled != requested.always_thinking_enabled {
        Some(json!({
            "alwaysThinkingEnabled": requested
                .always_thinking_enabled
                .map(Value::from)
                .unwrap_or(Value::Null),
        }))
    } else {
        None
    };

    let mut combined = serde_json::Map::new();
    let effort_changed = current.effort != requested.effort
        && current.effort.as_deref() != Some("max")
        && requested.effort.as_deref() != Some("max");
    if effort_changed {
        combined.insert(
            "effortLevel".to_string(),
            requested
                .effort
                .as_deref()
                .map(|effort| json!(effort))
                .unwrap_or(Value::Null),
        );
    }
    if current.ultracode != requested.ultracode {
        combined.insert(
            "ultracode".to_string(),
            if requested.ultracode { json!(true) } else { Value::Null },
        );
    }
    if current.fast_mode != requested.fast_mode {
        combined.insert(
            "fastMode".to_string(),
            if requested.fast_mode { json!(true) } else { Value::Null },
        );
    }
    let combined = (!combined.is_empty()).then(|| Value::Object(combined));
    (thinking, combined)
}

fn claude_enable_artifacts_from_settings(settings: &Value) -> bool {
    settings
        .pointer("/providers/claudeAgent/enableArtifacts")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn server_claude_enable_artifacts() -> bool {
    claude_enable_artifacts_from_settings(&crate::server_settings::current())
}

fn effective_claude_enable_artifacts(explicit: Option<bool>) -> bool {
    explicit.unwrap_or_else(server_claude_enable_artifacts)
}

fn claude_launch_key(
    binary_path: &str,
    home_path: Option<&str>,
    environment_fingerprint: &str,
    cwd: &str,
    runtime_mode: &str,
    selected_effort: Option<&str>,
    selected_settings: &Value,
    instance_id: Option<&str>,
    enable_artifacts: bool,
    provider_permission_mode: Option<&str>,
    max_thinking_tokens: Option<u64>,
) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        binary_path,
        home_path.unwrap_or(""),
        environment_fingerprint,
        cwd,
        runtime_mode,
        selected_effort.unwrap_or(""),
        selected_settings,
        instance_id.unwrap_or(""),
        enable_artifacts,
        provider_permission_mode.unwrap_or(""),
        max_thinking_tokens
            .map(|tokens| tokens.to_string())
            .unwrap_or_default()
    )
}

fn claude_child_environment_base(account_plan: &ClaudeAccountPlan) -> Vec<(String, String)> {
    let mut environment =
        normalize_environment_entries(&crate::provider_env::sanitized_claude_environment());
    if account_plan.account_boundary {
        crate::provider_env::isolate_claude_account_environment(&mut environment);
    }
    for (key, value) in &account_plan.environment {
        upsert_environment(&mut environment, key, value.clone());
    }
    if let Some(home) = account_plan.home_path.as_deref() {
        if account_plan.home_is_isolated {
            let _ = std::fs::create_dir_all(home);
        }
        for (key, value) in crate::claude_environment::home_environment(home) {
            upsert_environment(&mut environment, &key, value);
        }
        for (key, value) in &account_plan.home_overrides {
            upsert_environment(&mut environment, key, value.clone());
        }
    }
    environment
}

fn claude_child_environment(
    account_plan: &ClaudeAccountPlan,
    enable_artifacts: Option<bool>,
) -> Vec<(String, String)> {
    let mut environment = claude_child_environment_base(account_plan);
    let artifact_key = canonical_environment_key("CLAUDE_CODE_ARTIFACT");
    environment.retain(|(key, _)| *key != artifact_key);
    if enable_artifacts == Some(true) {
        environment.push((artifact_key, "1".to_string()));
    }
    environment
}

/// Environment for short-lived auxiliary Claude CLI calls. Unlike turn
/// sessions these do not apply Synara's Artifact opt-in policy; upstream only
/// builds the account/instance boundary and adds operation-specific keys at
/// the callsite.
pub(crate) fn claude_auxiliary_child_environment(
    instance_id: Option<&str>,
    explicit_home: Option<&str>,
    explicit_environment: Option<Vec<(String, String)>>,
) -> Vec<(String, String)> {
    let account_plan = claude_account_plan_with_environment(
        instance_id,
        explicit_home,
        explicit_environment,
    );
    claude_child_environment_base(&account_plan)
}

pub(crate) fn claude_auxiliary_process_command(
    binary_path: &str,
    instance_id: Option<&str>,
    explicit_home: Option<&str>,
    explicit_environment: Option<Vec<(String, String)>>,
    cwd: Option<&std::path::Path>,
) -> Command {
    let environment = claude_auxiliary_child_environment(
        instance_id,
        explicit_home,
        explicit_environment,
    );
    crate::acp_runner::provider_process_command_in_environment(binary_path, &environment, cwd)
}

fn claude_process_command(
    binary_path: &str,
    account_plan: &ClaudeAccountPlan,
    cwd: Option<&std::path::Path>,
    enable_artifacts: Option<bool>,
) -> Command {
    let environment = claude_child_environment(account_plan, enable_artifacts);
    crate::acp_runner::provider_process_command_in_environment(binary_path, &environment, cwd)
}

/// Build a version probe with the same account boundary a real session
/// launch would use. Provider health owns execution, timeout, and outcome
/// classification.
pub(crate) fn claude_version_command(
    binary_path: &str,
    instance_id: Option<&str>,
) -> Command {
    let account_plan = claude_account_plan(instance_id, None);
    let mut command = claude_process_command(binary_path, &account_plan, None, None);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Build a short-lived Claude CLI probe with the same account boundary a real
/// session launch would use. Provider health owns execution and timeout.
pub(crate) fn claude_auth_status_command(
    binary_path: &str,
    instance_id: Option<&str>,
) -> Command {
    let account_plan = claude_account_plan(instance_id, None);
    let mut command = claude_process_command(binary_path, &account_plan, None, None);
    command
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Build the lightweight stream-json session used only to read the Claude
/// initialization result. Provider health writes one initialize control
/// request, consumes the response, and kills the process before any user
/// prompt reaches the provider.
pub(crate) fn claude_subscription_probe_command(
    binary_path: &str,
    instance_id: Option<&str>,
) -> Command {
    let account_plan = claude_account_plan(instance_id, None);
    let mut command = claude_process_command(binary_path, &account_plan, None, None);
    command
        .args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--setting-sources",
            "user,project,local",
            "--no-session-persistence",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn spawn_claude(
    cwd: &str,
    binary_path: &str,
    account_plan: &ClaudeAccountPlan,
    permission_mode: Option<&str>,
    max_thinking_tokens: Option<u64>,
    enable_artifacts: Option<bool>,
    model: Option<&str>,
    effort: Option<&str>,
    settings: Option<&Value>,
    resume: Option<&str>,
    thread_id: Option<&str>,
    _instance_id: Option<&str>,
) -> Result<(Child, ChildStdin, ClaudeStdout), WsErr> {
    let mut args = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
    ];
    args.extend(permission_spawn_args(permission_mode));
    args.extend(max_thinking_spawn_args(max_thinking_tokens));
    if let Some(model) = model {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    // Only `max` is spawn-fixed. Lower efforts live in the mutable Settings
    // layer (`effortLevel`) so a later selection can apply without a restart.
    if let Some(effort) = effort.filter(|effort| *effort == "max") {
        args.push("--effort".to_string());
        args.push(effort.to_string());
    }
    if let Some(settings) =
        settings.filter(|value| !value.as_object().is_none_or(|object| object.is_empty()))
    {
        args.push("--settings".to_string());
        args.push(settings.to_string());
    }
    if let Some(sid) = resume {
        args.push("--resume".to_string());
        args.push(sid.to_string());
    }
    let mcp_config = json!({
        "mcpServers": {"synara": {
            "type": "http",
            "url": crate::agent_gateway_mcp::agent_gateway_url(),
            "headers": {"Authorization": format!("Bearer {}", match thread_id {
                Some(tid) => crate::agent_gateway_mcp::issue_thread_token(tid),
                None => crate::agent_gateway_mcp::agent_gateway_token().to_string(),
            })},
        }}
    });
    args.push("--mcp-config".to_string());
    args.push(mcp_config.to_string());

    let mut command = claude_process_command(
        binary_path,
        account_plan,
        Some(std::path::Path::new(cwd)),
        enable_artifacts,
    );
    command
        .args(&args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|e| err(format!("could not launch `claude` CLI: {e}")))?;
    let stdin = child.stdin.take().ok_or_else(|| err("claude stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| err("claude stdout"))?;
    Ok((child, stdin, ClaudeStdout::from_child(stdout)))
}

fn read_json_line(reader: &ClaudeStdout) -> Result<Option<Value>, WsErr> {
    Ok(reader.recv_blocking())
}

fn send_control_request(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
    request_id: &str,
    request: Value,
) -> Result<Receiver<Value>, WsErr> {
    let (tx, rx) = mpsc::channel();
    {
        let mut pending = reader
            .pending
            .lock()
            .map_err(|_| err("claude control pending"))?;
        if pending.closed {
            return Err(err("claude control channel closed"));
        }
        pending.waiters.insert(request_id.to_string(), tx);
    }
    if let Err(error) = write_line(
        stdin,
        &json!({
            "request_id": request_id,
            "type": "control_request",
            "request": request,
        }),
    ) {
        if let Ok(mut pending) = reader.pending.lock() {
            pending.waiters.remove(request_id);
        }
        return Err(error);
    }
    Ok(rx)
}

fn parse_control_response(value: Value) -> Result<Value, WsErr> {
    if value.pointer("/response/subtype").and_then(Value::as_str) == Some("success") {
        Ok(value
            .pointer("/response/response")
            .cloned()
            .unwrap_or(json!({})))
    } else {
        let msg = value
            .pointer("/response/error")
            .and_then(Value::as_str)
            .unwrap_or("claude control request failed");
        Err(err(msg))
    }
}

fn control_request_response(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
    request_id: &str,
    request: Value,
    operation: &str,
) -> Result<Value, WsErr> {
    let rx = send_control_request(stdin, reader, request_id, request)?;
    match rx.recv() {
        Ok(value) => parse_control_response(value),
        Err(_) => Err(err(format!("claude exited during {operation}"))),
    }
}

fn finish_context_usage_request(
    reader: &ClaudeStdout,
    request_id: &str,
    rx: &Receiver<Value>,
    control_enabled: &mut bool,
    timeout: Duration,
) -> Option<Value> {
    match rx.recv_timeout(timeout) {
        Ok(value) => parse_control_response(value).ok(),
        Err(RecvTimeoutError::Timeout) => {
            if let Ok(mut pending) = reader.pending.lock() {
                pending.waiters.remove(request_id);
            }
            // A missing control response otherwise blocks every future turn.
            *control_enabled = false;
            None
        }
        Err(RecvTimeoutError::Disconnected) => None,
    }
}

fn read_claude_context_usage(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
    control_enabled: &mut bool,
) -> Option<Value> {
    if !*control_enabled {
        return None;
    }
    let request_id = format!("synara-context-usage-{}", uuid_v4());
    let rx = send_control_request(
        stdin,
        reader,
        &request_id,
        json!({"subtype": "get_context_usage", "detail": "summary"}),
    )
    .ok()?;
    finish_context_usage_request(
        reader,
        &request_id,
        &rx,
        control_enabled,
        CLAUDE_CONTEXT_USAGE_TIMEOUT,
    )
}

fn initialize_cli_response(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
) -> Result<Value, WsErr> {
    control_request_response(
        stdin,
        reader,
        "synara-initialize",
        json!({"subtype": "initialize"}),
        "initialize",
    )
}

fn set_permission_mode(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
    mode: &str,
) -> Result<(), WsErr> {
    control_request_response(
        stdin,
        reader,
        &format!("synara-permission-{}", uuid_v4()),
        json!({"subtype": "set_permission_mode", "mode": mode}),
        "setPermissionMode",
    )
    .map(|_| ())
}

fn set_model(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
    model: &str,
) -> Result<(), WsErr> {
    control_request_response(
        stdin,
        reader,
        &format!("synara-model-{}", uuid_v4()),
        json!({"subtype": "set_model", "model": model}),
        "setModel",
    )
    .map(|_| ())
}

fn apply_flag_settings(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
    settings: Value,
) -> Result<(), WsErr> {
    control_request_response(
        stdin,
        reader,
        &format!("synara-flag-settings-{}", uuid_v4()),
        json!({"subtype": "apply_flag_settings", "settings": settings}),
        "applyFlagSettings",
    )
    .map(|_| ())
}

fn initialize_cli(
    stdin: &Arc<Mutex<ChildStdin>>,
    reader: &ClaudeStdout,
) -> Result<Value, WsErr> {
    initialize_cli_response(stdin, reader)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaudeEffortControlSource {
    ApiEffort,
    ProviderSetting,
    PromptPrefix,
}

#[derive(Clone, Copy)]
struct ClaudeStaticEffort {
    value: &'static str,
    label: &'static str,
    is_default: bool,
    control_source: ClaudeEffortControlSource,
    api_effort_value: Option<&'static str>,
    description: Option<&'static str>,
}

const fn claude_api_effort(
    value: &'static str,
    label: &'static str,
    is_default: bool,
) -> ClaudeStaticEffort {
    ClaudeStaticEffort {
        value,
        label,
        is_default,
        control_source: ClaudeEffortControlSource::ApiEffort,
        api_effort_value: None,
        description: None,
    }
}

const fn claude_prompt_effort(
    value: &'static str,
    label: &'static str,
) -> ClaudeStaticEffort {
    ClaudeStaticEffort {
        value,
        label,
        is_default: false,
        control_source: ClaudeEffortControlSource::PromptPrefix,
        api_effort_value: None,
        description: None,
    }
}

const fn claude_code_mode_effort(
    value: &'static str,
    label: &'static str,
    api_effort_value: &'static str,
    description: &'static str,
) -> ClaudeStaticEffort {
    ClaudeStaticEffort {
        value,
        label,
        is_default: false,
        control_source: ClaudeEffortControlSource::ProviderSetting,
        api_effort_value: Some(api_effort_value),
        description: Some(description),
    }
}

#[derive(Clone, Copy)]
struct ClaudeContextOption {
    value: &'static str,
    label: &'static str,
    is_default: bool,
}

struct ClaudeStaticCapabilities {
    efforts: &'static [ClaudeStaticEffort],
    supports_fast_mode: bool,
    supports_thinking_toggle: bool,
    auto_compact_window_options: &'static [ClaudeContextOption],
}

const CLAUDE_NO_FAST_XHIGH: [ClaudeStaticEffort; 6] = [
    claude_api_effort("low", "Low", false),
    claude_api_effort("medium", "Medium", false),
    claude_api_effort("high", "High", true),
    claude_api_effort("xhigh", "Extra High", false),
    claude_api_effort("max", "Max", false),
    claude_code_mode_effort("ultracode", "Ultracode", "xhigh", "xhigh + workflows"),
];
const CLAUDE_FLAGSHIP: [ClaudeStaticEffort; 7] = [
    claude_api_effort("low", "Low", false),
    claude_api_effort("medium", "Medium", false),
    claude_api_effort("high", "High", true),
    claude_api_effort("xhigh", "Extra High", false),
    claude_api_effort("max", "Max", false),
    claude_prompt_effort("ultrathink", "Ultrathink"),
    claude_code_mode_effort("ultracode", "Ultracode", "xhigh", "xhigh + workflows"),
];
const CLAUDE_EXTENDED: [ClaudeStaticEffort; 5] = [
    claude_api_effort("low", "Low", false),
    claude_api_effort("medium", "Medium", false),
    claude_api_effort("high", "High", true),
    claude_api_effort("max", "Max", false),
    claude_prompt_effort("ultrathink", "Ultrathink"),
];
const CLAUDE_OPUS_45: [ClaudeStaticEffort; 3] = [
    claude_api_effort("low", "Low", false),
    claude_api_effort("medium", "Medium", false),
    claude_api_effort("high", "High", true),
];
const CLAUDE_AUTO_COMPACT_WINDOWS: [ClaudeContextOption; 4] = [
    ClaudeContextOption {
        value: "auto",
        label: "Auto (Claude Code)",
        is_default: true,
    },
    ClaudeContextOption {
        value: "200k",
        label: "200k",
        is_default: false,
    },
    ClaudeContextOption {
        value: "400k",
        label: "400k",
        is_default: false,
    },
    ClaudeContextOption {
        value: "1m",
        label: "1M",
        is_default: false,
    },
];

const CLAUDE_NO_FAST_XHIGH_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_NO_FAST_XHIGH,
    supports_fast_mode: false,
    supports_thinking_toggle: false,
    auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS,
};
const CLAUDE_FABLE_52_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_NO_FAST_XHIGH,
    supports_fast_mode: true,
    supports_thinking_toggle: false,
    auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS,
};
const CLAUDE_OPUS_5_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_NO_FAST_XHIGH,
    supports_fast_mode: true,
    supports_thinking_toggle: false,
    auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS,
};
const CLAUDE_FLAGSHIP_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_FLAGSHIP,
    supports_fast_mode: true,
    supports_thinking_toggle: false,
    auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS,
};
const CLAUDE_EXTENDED_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_EXTENDED,
    supports_fast_mode: true,
    supports_thinking_toggle: false,
    auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS,
};
const CLAUDE_EXTENDED_NOFAST_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_EXTENDED,
    supports_fast_mode: false,
    supports_thinking_toggle: false,
    auto_compact_window_options: &CLAUDE_AUTO_COMPACT_WINDOWS,
};
const CLAUDE_OPUS_45_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &CLAUDE_OPUS_45,
    supports_fast_mode: false,
    supports_thinking_toggle: false,
    auto_compact_window_options: &[],
};
const CLAUDE_HAIKU_45_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &[],
    supports_fast_mode: false,
    supports_thinking_toggle: true,
    auto_compact_window_options: &[],
};
const CLAUDE_EMPTY_CAPS: ClaudeStaticCapabilities = ClaudeStaticCapabilities {
    efforts: &[],
    supports_fast_mode: false,
    supports_thinking_toggle: false,
    auto_compact_window_options: &[],
};

fn strip_claude_context_suffix(value: &str) -> &str {
    let trimmed = value.trim();
    if let Some(body) = trimmed.strip_suffix(']') {
        if let Some(start) = body.rfind('[') {
            return body[..start].trim();
        }
    }
    trimmed
}

fn claude_alias_slug(key: &str) -> Option<&'static str> {
    match key {
        "fable" | "fable-5.2" | "claude-fable-5.2" | "claude-fable-5-2" => {
            Some("claude-fable-5-2")
        }
        "fable-5.1" | "claude-fable-5.1" | "claude-fable-5-1" => Some("claude-fable-5-1"),
        "fable-5" | "claude-fable-5" => Some("claude-fable-5"),
        "opus" | "opus-5.5" | "claude-opus-5.5" | "claude-opus-5-5" => Some("claude-opus-5-5"),
        "opus-5" | "claude-opus-5" => Some("claude-opus-5"),
        "opus-4.8" | "claude-opus-4.8" | "claude-opus-4-8-20260528" => Some("claude-opus-4-8"),
        "opus-4.7" | "claude-opus-4.7" | "claude-opus-4-7-20260416" => Some("claude-opus-4-7"),
        "opus-4.6" | "claude-opus-4.6" | "claude-opus-4-6-20251117" => Some("claude-opus-4-6"),
        "opus-4.5" | "claude-opus-4.5" | "claude-opus-4-5-20250120" => Some("claude-opus-4-5"),
        "sonnet" | "sonnet-5.5" | "claude-sonnet-5.5" | "claude-sonnet-5-5" => {
            Some("claude-sonnet-5-5")
        }
        "sonnet-5" | "claude-sonnet-5" => Some("claude-sonnet-5"),
        "sonnet-4.6" | "claude-sonnet-4.6" | "claude-sonnet-4-6-20251117" => {
            Some("claude-sonnet-4-6")
        }
        "haiku" | "haiku-5.5" | "claude-haiku-5.5" | "claude-haiku-5-5" => {
            Some("claude-haiku-5-5")
        }
        "haiku-4.5" | "claude-haiku-4.5" | "claude-haiku-4-5-20251001" => Some("claude-haiku-4-5"),
        _ => None,
    }
}

fn claude_normalized_model_key(model: &str) -> String {
    let base = strip_claude_context_suffix(model);
    let lower = base.to_lowercase();
    claude_alias_slug(&lower)
        .map(str::to_string)
        .unwrap_or(lower)
}

fn exact_claude_static_capabilities(slug: &str) -> &'static ClaudeStaticCapabilities {
    match slug {
        "claude-fable-5-2" => &CLAUDE_FABLE_52_CAPS,
        "claude-fable-5-1" | "claude-fable-5" => &CLAUDE_NO_FAST_XHIGH_CAPS,
        "claude-opus-5-5" | "claude-opus-5" => &CLAUDE_OPUS_5_CAPS,
        "claude-opus-4-8" | "claude-opus-4-7" => &CLAUDE_FLAGSHIP_CAPS,
        "claude-opus-4-6" => &CLAUDE_EXTENDED_CAPS,
        "claude-opus-4-5" => &CLAUDE_OPUS_45_CAPS,
        "claude-sonnet-5-5" | "claude-sonnet-5" | "claude-haiku-5-5" => {
            &CLAUDE_NO_FAST_XHIGH_CAPS
        }
        "claude-sonnet-4-6" => &CLAUDE_EXTENDED_NOFAST_CAPS,
        "claude-haiku-4-5" => &CLAUDE_HAIKU_45_CAPS,
        _ => &CLAUDE_EMPTY_CAPS,
    }
}

fn newest_known_claude_family_model(
    slug: &str,
) -> Option<(&'static str, u32, u32, &'static ClaudeStaticCapabilities)> {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^claude-(fable|opus|sonnet|haiku)-(\d{1,2})(?:-(\d{1,2}))?(?:-\d{8})?$")
            .expect("claude family model pattern")
    });
    let captures = PATTERN.captures(slug)?;
    let family = captures.get(1)?.as_str();
    let major = captures.get(2)?.as_str().parse::<u32>().ok()?;
    let minor = captures
        .get(3)
        .and_then(|value| value.as_str().parse::<u32>().ok())
        .unwrap_or(0);
    let (newest_slug, newest_major, newest_minor) = match family {
        "fable" => ("claude-fable-5-2", 5, 2),
        "opus" => ("claude-opus-5-5", 5, 5),
        "sonnet" => ("claude-sonnet-5-5", 5, 5),
        "haiku" => ("claude-haiku-5-5", 5, 5),
        _ => return None,
    };
    ((major, minor) > (newest_major, newest_minor)).then(|| {
        (
            newest_slug,
            newest_major,
            newest_minor,
            exact_claude_static_capabilities(newest_slug),
        )
    })
}

/// Static startup capability fallback for a Claude model id, mirroring
/// upstream `getModelCapabilities(PROVIDER, model)`: exact catalog entries win,
/// and only ids newer than every catalog release of a known family borrow that
/// family's newest capabilities.
fn claude_static_capabilities(model: &str) -> &'static ClaudeStaticCapabilities {
    let normalized = claude_normalized_model_key(model);
    let exact = exact_claude_static_capabilities(&normalized);
    if !std::ptr::eq(exact, &CLAUDE_EMPTY_CAPS) {
        return exact;
    }
    newest_known_claude_family_model(&normalized)
        .map(|(_, _, _, capabilities)| capabilities)
        .unwrap_or(&CLAUDE_EMPTY_CAPS)
}

#[derive(Clone)]
struct ClaudeEffortLevel {
    value: String,
    label: String,
    is_default: bool,
    control_source: ClaudeEffortControlSource,
    api_effort_value: Option<String>,
    description: Option<String>,
}

struct ClaudeDiscoveredModelCapabilities {
    efforts: Vec<ClaudeEffortLevel>,
    prompt_injected_efforts: Vec<String>,
    supports_fast_mode: bool,
    supports_thinking_toggle: bool,
    auto_compact_window_options: &'static [ClaudeContextOption],
}

fn claude_effort_fallback_label(value: &str) -> String {
    if value == "xhigh" {
        return "Extra High".to_string();
    }
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn claude_static_effort_levels(
    base: &'static ClaudeStaticCapabilities,
) -> Vec<ClaudeEffortLevel> {
    base.efforts
        .iter()
        .map(|level| ClaudeEffortLevel {
            value: level.value.to_string(),
            label: level.label.to_string(),
            is_default: level.is_default,
            control_source: level.control_source,
            api_effort_value: level.api_effort_value.map(str::to_string),
            description: level.description.map(str::to_string),
        })
        .collect()
}

/// Port of upstream `claudeModelCapabilities`: the CLI's live effort metadata
/// overrides the static ladder, while the static provider-setting and
/// prompt-prefix modes survive the merge under their upstream conditions.
fn claude_discovered_model_capabilities(model: &Value) -> ClaudeDiscoveredModelCapabilities {
    let resolved = model
        .get("resolvedModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let value = model.get("value").and_then(Value::as_str).unwrap_or("");
    let base = claude_static_capabilities(resolved.unwrap_or(value));
    let base_levels = claude_static_effort_levels(base);
    let default_effort = base_levels
        .iter()
        .find(|level| level.is_default)
        .map(|level| level.value.clone());
    let adaptive_thinking =
        model.get("supportsAdaptiveThinking").and_then(Value::as_bool) == Some(true);
    let api_efforts = if model.get("supportsEffort").and_then(Value::as_bool) == Some(false) {
        Some(Vec::new())
    } else {
        model
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
    };

    let (efforts, prompt_injected_efforts) = match api_efforts {
        None => (
            base_levels.clone(),
            base_levels
                .iter()
                .filter(|level| level.control_source == ClaudeEffortControlSource::PromptPrefix)
                .map(|level| level.value.clone())
                .collect(),
        ),
        Some(api_efforts) => {
            let native_efforts = api_efforts
                .iter()
                .map(|effort| {
                    let label = base_levels
                        .iter()
                        .find(|level| level.value == *effort)
                        .map(|level| level.label.clone())
                        .unwrap_or_else(|| claude_effort_fallback_label(effort));
                    ClaudeEffortLevel {
                        value: effort.clone(),
                        label,
                        is_default: default_effort.as_deref() == Some(effort.as_str()),
                        control_source: ClaudeEffortControlSource::ApiEffort,
                        api_effort_value: None,
                        description: None,
                    }
                })
                .collect::<Vec<_>>();
            let modes = if native_efforts.is_empty() {
                Vec::new()
            } else {
                base_levels
                    .iter()
                    .filter(|level| match level.control_source {
                        ClaudeEffortControlSource::ProviderSetting => level
                            .api_effort_value
                            .as_ref()
                            .is_some_and(|api_value| api_efforts.contains(api_value)),
                        ClaudeEffortControlSource::PromptPrefix => !adaptive_thinking,
                        ClaudeEffortControlSource::ApiEffort => false,
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let prompt_injected_efforts = modes
                .iter()
                .filter(|level| level.control_source == ClaudeEffortControlSource::PromptPrefix)
                .map(|level| level.value.clone())
                .collect();
            let mut merged = native_efforts;
            merged.extend(modes);
            (merged, prompt_injected_efforts)
        }
    };
    let supports_fast_mode = model
        .get("supportsFastMode")
        .and_then(Value::as_bool)
        .unwrap_or(base.supports_fast_mode);
    let supports_thinking_toggle = if adaptive_thinking {
        false
    } else {
        base.supports_thinking_toggle
    };
    ClaudeDiscoveredModelCapabilities {
        efforts,
        prompt_injected_efforts,
        supports_fast_mode,
        supports_thinking_toggle,
        auto_compact_window_options: base.auto_compact_window_options,
    }
}

fn claude_option_descriptors(caps: &ClaudeDiscoveredModelCapabilities) -> Vec<Value> {
    let mut descriptors = Vec::new();
    if !caps.efforts.is_empty() {
        let options = caps
            .efforts
            .iter()
            .filter(|level| level.value != "default")
            .map(|level| {
                let mut row = serde_json::Map::new();
                row.insert("id".to_string(), json!(level.value));
                row.insert("label".to_string(), json!(level.label));
                if let Some(description) = level
                    .description
                    .as_deref()
                    .filter(|description| !description.is_empty())
                {
                    row.insert("description".to_string(), json!(description));
                }
                if level.is_default {
                    row.insert("isDefault".to_string(), json!(true));
                }
                Value::Object(row)
            })
            .collect::<Vec<_>>();
        let default_value = caps
            .efforts
            .iter()
            .find(|level| level.is_default && level.value != "default")
            .map(|level| level.value.clone())
            .filter(|value| {
                options
                    .iter()
                    .any(|row| row.get("id").and_then(Value::as_str) == Some(value.as_str()))
            });
        let mut descriptor = serde_json::Map::new();
        descriptor.insert("id".to_string(), json!("effort"));
        descriptor.insert("label".to_string(), json!("Reasoning"));
        descriptor.insert("type".to_string(), json!("select"));
        descriptor.insert("options".to_string(), Value::Array(options));
        if let Some(value) = default_value {
            descriptor.insert("currentValue".to_string(), json!(value));
        }
        if !caps.prompt_injected_efforts.is_empty() {
            descriptor.insert(
                "promptInjectedValues".to_string(),
                json!(caps.prompt_injected_efforts),
            );
        }
        descriptors.push(Value::Object(descriptor));
    }
    if !caps.auto_compact_window_options.is_empty() {
        let options = caps
            .auto_compact_window_options
            .iter()
            .map(|option| {
                let mut row = serde_json::Map::new();
                row.insert("id".to_string(), json!(option.value));
                row.insert("label".to_string(), json!(option.label));
                if option.is_default {
                    row.insert("isDefault".to_string(), json!(true));
                }
                Value::Object(row)
            })
            .collect::<Vec<_>>();
        let default_value = caps
            .auto_compact_window_options
            .iter()
            .find(|option| option.is_default)
            .map(|option| option.value);
        let mut descriptor = serde_json::Map::new();
        descriptor.insert("id".to_string(), json!("autoCompactWindow"));
        descriptor.insert("label".to_string(), json!("Auto-compact"));
        descriptor.insert("type".to_string(), json!("select"));
        descriptor.insert("options".to_string(), Value::Array(options));
        if let Some(value) = default_value {
            descriptor.insert("currentValue".to_string(), json!(value));
        }
        descriptors.push(Value::Object(descriptor));
    }
    if caps.supports_fast_mode {
        descriptors.push(json!({
            "id": "fastMode",
            "label": "Fast Mode",
            "type": "boolean",
        }));
    }
    if caps.supports_thinking_toggle {
        descriptors.push(json!({
            "id": "thinking",
            "label": "Thinking",
            "type": "boolean",
            "currentValue": true,
        }));
    }
    descriptors
}

fn normalize_claude_commands(commands: &[Value]) -> Vec<Value> {
    commands
        .iter()
        .filter_map(|command| {
            let name = command
                .get("name")
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if name.is_empty() {
                return None;
            }
            let mut object = json!({"name": name});
            if let Some(description) = command.get("description").and_then(Value::as_str) {
                if !description.trim().is_empty() {
                    object["description"] = json!(description);
                }
            }
            Some(object)
        })
        .collect()
}

fn normalize_claude_agents(agents: &[Value]) -> Vec<Value> {
    agents
        .iter()
        .filter_map(|agent| {
            let name = agent.get("name").and_then(Value::as_str)?;
            let mut object = json!({"name": name, "displayName": name});
            if let Some(description) = agent
                .get("description")
                .and_then(Value::as_str)
                .filter(|description| !description.is_empty())
            {
                object["description"] = json!(description);
            }
            if let Some(model) = agent
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
            {
                object["model"] = json!(model);
            }
            Some(object)
        })
        .collect()
}

fn claude_catalog_from_initialize(init: &Value) -> Value {
    let commands = normalize_claude_commands(
        &init
            .get("commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    let models = init
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|model| {
            let value = model
                .get("value")
                .and_then(Value::as_str)?
                .trim()
                .to_string();
            if value.is_empty() {
                return None;
            }
            let caps = claude_discovered_model_capabilities(model);
            let option_descriptors = claude_option_descriptors(&caps);
            let has_native_efforts = model.get("supportsEffort").and_then(Value::as_bool)
                == Some(false)
                || model.get("supportedEffortLevels").is_some_and(Value::is_array);
            let mut object = serde_json::Map::new();
            object.insert("slug".to_string(), json!(value));
            if let Some(resolved) = model
                .get("resolvedModel")
                .and_then(Value::as_str)
                .filter(|resolved| !resolved.is_empty())
            {
                object.insert("resolvedModel".to_string(), json!(resolved));
            }
            object.insert(
                "name".to_string(),
                json!(model.get("displayName").and_then(Value::as_str).unwrap_or("")),
            );
            if !option_descriptors.is_empty() {
                object.insert(
                    "optionDescriptors".to_string(),
                    Value::Array(option_descriptors),
                );
            }
            if has_native_efforts {
                object.insert(
                    "supportedReasoningEfforts".to_string(),
                    json!(caps
                        .efforts
                        .iter()
                        .map(|level| json!({"value": level.value, "label": level.label}))
                        .collect::<Vec<_>>()),
                );
            }
            if let Some(fast) = model.get("supportsFastMode").and_then(Value::as_bool) {
                object.insert("supportsFastMode".to_string(), json!(fast));
            }
            if model.get("supportsAdaptiveThinking").and_then(Value::as_bool) == Some(true) {
                object.insert("supportsThinkingToggle".to_string(), json!(false));
            }
            if let Some(auto) = model.get("supportsAutoMode").and_then(Value::as_bool) {
                object.insert("supportsAutoMode".to_string(), json!(auto));
            }
            Some(Value::Object(object))
        })
        .collect::<Vec<_>>();
    let agents = normalize_claude_agents(
        &init
            .get("agents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    json!({"commands": commands, "models": models, "agents": agents})
}

fn new_session_discovery(
    init: &Value,
    instance_id: Option<&str>,
    binary_path: &str,
    account_plan: &ClaudeAccountPlan,
    cwd: &str,
    enable_artifacts: bool,
) -> SharedClaudeSessionDiscovery {
    let commands = normalize_claude_commands(
        &init
            .get("commands")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    let init_tool_names = init.get("tools").and_then(Value::as_array).map(|tools| {
        tools
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>()
    });
    let agents = init
        .get("agents")
        .and_then(Value::as_array)
        .map(|agents| normalize_claude_agents(agents));
    Arc::new(Mutex::new(ClaudeSessionDiscovery {
        commands,
        agents,
        init_tool_names,
        artifacts_enabled: enable_artifacts,
        command_discovery_key: claude_discovery_key(
            instance_id,
            binary_path,
            account_plan.home_path.as_deref(),
            &account_plan.environment_fingerprint,
            Some(cwd),
        ),
        account_discovery_key: claude_discovery_key(
            instance_id,
            binary_path,
            account_plan.home_path.as_deref(),
            &account_plan.environment_fingerprint,
            None,
        ),
    }))
}

/// Discover the official CLI's session catalog by initializing a temporary
/// stream-json process. The process exits before any user prompt and only the
/// official binary reads its configured credentials.
type SharedDiscoverySlot = Arc<(Mutex<Option<Result<Value, String>>>, std::sync::Condvar)>;

static CLAUDE_DISCOVERY_IN_FLIGHT: LazyLock<Mutex<HashMap<String, SharedDiscoverySlot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
struct ClaudeDiscoverySerialState {
    next_ticket: u64,
    serving: u64,
}

static CLAUDE_DISCOVERY_SERIAL: LazyLock<(Mutex<ClaudeDiscoverySerialState>, std::sync::Condvar)> =
    LazyLock::new(|| {
        (
            Mutex::new(ClaudeDiscoverySerialState {
                next_ticket: 0,
                serving: 0,
            }),
            std::sync::Condvar::new(),
        )
    });

/// FIFO equivalent of upstream `commandDiscoveryTail`. The permit releases
/// the queue mutex while the process runs and always advances the tail on
/// drop, including error paths.
struct ClaudeDiscoverySerialPermit;

impl Drop for ClaudeDiscoverySerialPermit {
    fn drop(&mut self) {
        let (lock, condvar) = &*CLAUDE_DISCOVERY_SERIAL;
        if let Ok(mut state) = lock.lock() {
            state.serving = state.serving.wrapping_add(1);
        }
        condvar.notify_all();
    }
}

fn acquire_claude_discovery_serial() -> Result<ClaudeDiscoverySerialPermit, WsErr> {
    let (lock, condvar) = &*CLAUDE_DISCOVERY_SERIAL;
    let mut state = lock
        .lock()
        .map_err(|_| err("claude discovery serial"))?;
    let ticket = state.next_ticket;
    state.next_ticket = state.next_ticket.wrapping_add(1);
    while ticket != state.serving {
        state = condvar
            .wait(state)
            .map_err(|_| err("claude discovery serial"))?;
    }
    drop(state);
    Ok(ClaudeDiscoverySerialPermit)
}

/// Run one temporary discovery process at a time while callers for the same
/// process identity join the in-flight result, upstream pendingCommandDiscoveries
/// plus commandDiscoveryTail. The shared result is in-memory only; durable or
/// provider-cache reuse remains the caller's responsibility.
fn shared_json_discovery_result_with_policy(
    key: &str,
    serialize_distinct: bool,
    discover: impl FnOnce() -> Result<Value, WsErr>,
) -> Result<Value, WsErr> {
    let (slot, leader) = {
        let mut map = CLAUDE_DISCOVERY_IN_FLIGHT
            .lock()
            .map_err(|_| err("claude discovery map"))?;
        if let Some(existing) = map.get(key) {
            (existing.clone(), false)
        } else {
            let slot: SharedDiscoverySlot = Arc::new((Mutex::new(None), std::sync::Condvar::new()));
            map.insert(key.to_string(), slot.clone());
            (slot, true)
        }
    };

    if !leader {
        let (lock, condvar) = &*slot;
        let mut completed = lock.lock().map_err(|_| err("claude discovery wait"))?;
        loop {
            if let Some(result) = completed.clone() {
                return result.map_err(err);
            }
            completed = condvar
                .wait(completed)
                .map_err(|_| err("claude discovery wait"))?;
        }
    }

    let result = if serialize_distinct {
        let _serial = acquire_claude_discovery_serial()?;
        discover().map_err(|error| error.0)
    } else {
        discover().map_err(|error| error.0)
    };
    {
        let (lock, condvar) = &*slot;
        if let Ok(mut completed) = lock.lock() {
            *completed = Some(result.clone());
        }
        condvar.notify_all();
    }
    if let Ok(mut map) = CLAUDE_DISCOVERY_IN_FLIGHT.lock() {
        if map.get(key).is_some_and(|current| Arc::ptr_eq(current, &slot)) {
            map.remove(key);
        }
    }
    result.map_err(err)
}

fn shared_json_discovery_result(
    key: &str,
    discover: impl FnOnce() -> Result<Value, WsErr>,
) -> Result<Value, WsErr> {
    shared_json_discovery_result_with_policy(key, true, discover)
}

fn shared_json_model_discovery_result(
    key: &str,
    discover: impl FnOnce() -> Result<Value, WsErr>,
) -> Result<Value, WsErr> {
    // Model lookup single-flight belongs to ProviderDiscoveryService upstream,
    // not to the adapter's command discovery tail: distinct model lookups may
    // run their temporary processes concurrently.
    shared_json_discovery_result_with_policy(key, false, discover)
}

pub fn discover_model_catalog_for_instance(
    cwd: &str,
    instance_id: Option<&str>,
) -> Result<Value, WsErr> {
    let cwd = if !cwd.trim().is_empty() && std::path::Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    let discovery_key = claude_discovery_key(
        instance_id,
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        Some(&cwd),
    );
    // Namespace the provider-service model lane from the adapter command lane;
    // upstream never joins those two distinct discovery promises.
    let pending_key = json!(["models", discovery_key]).to_string();
    shared_json_model_discovery_result(&pending_key, || {
        discover_catalog_process(&cwd, instance_id, None)
    })
}

pub fn discover_catalog_with_artifacts(
    cwd: &str,
    enable_artifacts: Option<bool>,
) -> Result<Value, WsErr> {
    discover_catalog_for_instance_with_artifacts(cwd, None, enable_artifacts)
}

pub fn discover_catalog_for_instance_with_artifacts(
    cwd: &str,
    instance_id: Option<&str>,
    enable_artifacts: Option<bool>,
) -> Result<Value, WsErr> {
    let cwd = if !cwd.trim().is_empty() && std::path::Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    let discovery_key = claude_discovery_key(
        instance_id,
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        Some(&cwd),
    );
    let pending_key = json!([discovery_key, enable_artifacts]).to_string();
    shared_json_discovery_result(&pending_key, || {
        discover_catalog_process(&cwd, instance_id, enable_artifacts)
    })
}

fn discover_catalog_process(
    cwd: &str,
    instance_id: Option<&str>,
    enable_artifacts: Option<bool>,
) -> Result<Value, WsErr> {
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    let (mut child, stdin_raw, reader) = spawn_claude(
        cwd,
        &binary_path,
        &account_plan,
        configured_permission_mode("approval-required", None),
        None,
        enable_artifacts,
        None,
        None,
        None,
        None,
        None,
        None,
    )?;
    let stdin = Arc::new(Mutex::new(stdin_raw));
    let result = initialize_cli_response(&stdin, &reader)
        .map(|init| claude_catalog_from_initialize(&init));
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Compact a warm Claude session with the CLI's native `/compact` command.
/// This is intentionally limited to idle parked sessions: compaction is a
/// session mutation, not something to multiplex with a live turn.
pub fn compact_thread(thread_id: &str) -> Result<bool, WsErr> {
    if has_running_turn(thread_id) {
        return Err(err("cannot compact while a turn is running"));
    }
    let mut parked = {
        let mut parked_map = PARKED.lock().map_err(|_| err("claude parked map"))?;
        match parked_map.remove(thread_id) {
            Some(parked) => parked,
            None => return Ok(false),
        }
    };
    let result = (|| -> Result<bool, WsErr> {
        write_line(
            &parked.stdin,
            &user_message(vec![json!({"type":"text","text":"/compact"})]),
        )?;
        loop {
            let Some(v) = read_json_line(&parked.reader)? else {
                return Err(err("claude exited during compaction"));
            };
            if v.get("type").and_then(Value::as_str) == Some("result") {
                let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
                if subtype == "success" {
                    return Ok(true);
                }
                return Err(err(format!("claude compaction failed: {subtype}")));
            }
        }
    })();
    match result {
        Ok(value) => {
            let registered = if let Ok(mut parked_map) = PARKED.lock() {
                parked_map.insert(thread_id.to_string(), parked);
                true
            } else {
                drop_parked(parked);
                false
            };
            if registered {
                crate::parked_lru::register(thread_id, "claude");
            }
            Ok(value)
        }
        Err(error) => {
            drop_parked(parked);
            Err(error)
        }
    }
}

/// Start Claude's streaming-input CLI before the first prompt and park it
/// after the control initialize handshake. No user/model traffic is sent.
pub fn prewarm_thread(thread_id: &str) -> Result<bool, WsErr> {
    if has_running_turn(thread_id) {
        return Ok(false);
    }
    if let Ok(parked_map) = PARKED.lock() {
        if parked_map.contains_key(thread_id) {
            return Ok(false);
        }
    }
    let conn = open_state_rw()?;
    let (raw_cwd, runtime_mode, model_selection_json): (String, String, Option<String>) = conn
        .query_row(
            "SELECT COALESCE(NULLIF(working_directory, ''), NULLIF(worktree_path, ''), NULLIF(associated_worktree_path, ''), (SELECT workspace_root FROM projection_projects WHERE project_id=projection_threads.project_id), ''), \
                    COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id=?1), 'full-access'), \
                    model_selection_json \
             FROM projection_threads WHERE thread_id=?1",
            params![thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| err(format!("claude prewarm thread lookup: {e}")))?;
    let projection_session: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let cwd = if !raw_cwd.is_empty() && std::path::Path::new(&raw_cwd).is_dir() {
        raw_cwd
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let model_selection = model_selection_json
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let stored_session = match crate::orchestration_engine::synchronize_claude_launch_binding(
        &conn,
        thread_id,
        Some(&model_selection),
        &iso_now_ms(),
    )? {
        crate::orchestration_engine::ClaudeRuntimeBinding::NotApplicable => projection_session
            .or_else(|| {
                crate::provider_resume::imported_session_id(&conn, thread_id, "claudeAgent")
            }),
        crate::orchestration_engine::ClaudeRuntimeBinding::Authoritative(cursor) => {
            projection_session.or(cursor)
        }
    };
    let selected_model = selected_claude_model(&model_selection);
    let selected_effort = selected_claude_effort(&model_selection);
    let selected_settings = selected_claude_settings(&model_selection);
    let instance_id = model_selection.get("instanceId").and_then(Value::as_str);
    let binary_path = claude_binary_for_instance(instance_id, None);
    let account_plan = claude_account_plan(instance_id, None);
    let prewarm_enable_artifacts = server_claude_enable_artifacts();
    let prewarm_permission_mode = configured_permission_mode(&runtime_mode, None);
    let prewarm_spawn_settings = spawn_fixed_claude_settings(&selected_settings);
    let prewarm_spawn_effort = selected_effort.as_deref().filter(|effort| *effort == "max");
    let launch_key = claude_launch_key(
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        &cwd,
        &runtime_mode,
        prewarm_spawn_effort,
        &prewarm_spawn_settings,
        instance_id,
        prewarm_enable_artifacts,
        None,
        None,
    );
    let (mut child, stdin_raw, reader) = spawn_claude(
        &cwd,
        &binary_path,
        &account_plan,
        prewarm_permission_mode,
        None,
        Some(prewarm_enable_artifacts),
        selected_model.as_deref(),
        selected_effort.as_deref(),
        Some(&selected_settings),
        stored_session.as_deref(),
        Some(thread_id),
        instance_id,
    )?;
    let stdin = Arc::new(Mutex::new(stdin_raw));
    match initialize_cli(&stdin, &reader) {
        Ok(init) => {
            let discovery = new_session_discovery(
                &init,
                instance_id,
                &binary_path,
                &account_plan,
                &cwd,
                prewarm_enable_artifacts,
            );
            prime_session_agents_cache(&discovery);
            let resumed_process = stored_session.is_some();
            let mut token_accounting = ClaudeTokenAccounting::default();
            if resumed_process {
                token_accounting.mark_resumed_process();
            }
            let lifecycle_generation =
                if crate::orchestration_engine::current_provider_lifecycle_generation(
                    &conn, thread_id,
                )
                .is_some()
                {
                    match crate::orchestration_engine::provider_session_started(
                        &conn,
                        thread_id,
                        "claudeAgent",
                        &runtime_mode,
                        &iso_now_ms(),
                    ) {
                        Ok(generation) => Some(generation),
                        Err(error) => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(error);
                        }
                    }
                } else {
                    None
                };
            let parked = ParkedClaude {
                child,
                stdin,
                reader,
                session_id: stored_session,
                launch_key,
                lifecycle_generation,
                fast_mode_signature: None,
                last_result_uuid: None,
                cache_observation: None,
                token_accounting,
                last_known_token_usage: None,
                base_permission_mode: prewarm_permission_mode.map(str::to_string),
                spawn_permission_mode: spawn_permission_mode(prewarm_permission_mode),
                first_turn_spawn_mode_authoritative: true,
                last_interaction_mode: None,
                discovery,
                flag_state: selected_claude_flag_state(&model_selection),
                api_model: selected_model.clone(),
                context_usage: ClaudeContextUsageState::initial(
                    selected_model.as_deref(),
                    &selected_settings,
                ),
                known_background_task_ids: HashSet::new(),
                terminal_task_ids: HashSet::new(),
                task_state: ClaudeTaskState::default(),
                warned_unhandled_sdk_kinds: HashSet::new(),
            };
            let registered = if let Ok(mut parked_map) = PARKED.lock() {
                parked_map.insert(thread_id.to_string(), parked);
                true
            } else {
                drop_parked(parked);
                false
            };
            if registered {
                crate::parked_lru::register(thread_id, "claude");
            }
            Ok(true)
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

/// Upstream providerRuntimeActivityProjection writes exactly one
/// `turn.completed` row per settled turn; token/cost analytics read its
/// payload, so the runner must emit it even when the provider reported no
/// usage at all.
pub(crate) fn write_turn_completed_activity(
    conn: &rusqlite::Connection,
    thread_id: &str,
    turn_id: &str,
    state: &str,
    provider: &str,
    final_usage: Option<&Value>,
    error_message: Option<&str>,
) {
    let summary = match state {
        "completed" => "Turn completed",
        "interrupted" => "Turn interrupted",
        _ => "Turn failed",
    };
    let tone = if state == "completed" || state == "interrupted" {
        "info"
    } else {
        "error"
    };
    let mut payload = serde_json::Map::new();
    payload.insert("state".into(), json!(state));
    payload.insert("provider".into(), json!(provider));
    if let Some(usage) = final_usage {
        if let Some(mu) = usage.get("modelUsage").filter(|v| !v.is_null()) {
            payload.insert("modelUsage".into(), mu.clone());
        }
        if let Some(c) = usage.get("totalCostUsd").filter(|v| !v.is_null()) {
            payload.insert("totalCostUsd".into(), c.clone());
        }
        if let Some(c) = usage.get("cumulativeCostUsd").filter(|v| !v.is_null()) {
            payload.insert("cumulativeCostUsd".into(), c.clone());
        }
        for key in [
            "usage",
            "stopReason",
            "tokenAccountingVersion",
            "mainLoopTokens",
            "mainLoopCacheReadTokens",
            "claudeResultObserved",
            "errorCode",
            "httpStatus",
            "usageLimit",
        ] {
            if let Some(value) = usage.get(key).filter(|v| !v.is_null()) {
                payload.insert(key.into(), value.clone());
            }
        }
    }
    if let Some(msg) = error_message {
        payload.insert("errorMessage".into(), json!(msg));
    }
    let _ = append_activity(
        conn,
        thread_id,
        turn_id,
        tone,
        "turn.completed",
        summary,
        &Value::Object(payload),
    );
}


fn append_fast_mode_state_activity(thread_id: &str, turn_id: &str, payload: &Value) {
    if let Ok(conn) = open_state_rw() {
        let _ = append_activity(
            &conn,
            thread_id,
            turn_id,
            "info",
            "fast-mode.state",
            "Fast mode state reported",
            payload,
        );
    }
}

fn fast_mode_state_report(message: &Value) -> Option<(String, Value)> {
    let state = message.get("fast_mode_state").and_then(Value::as_str)?;
    if !matches!(state, "on" | "off" | "cooldown") {
        return None;
    }
    let reason = message
        .get("fast_mode_disabled_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty());
    let signature = format!("{}:{}", state, reason.unwrap_or(""));
    let mut payload = serde_json::Map::new();
    payload.insert("state".into(), json!(state));
    if let Some(reason) = reason {
        payload.insert("disabledReason".into(), json!(reason));
    }
    Some((signature, Value::Object(payload)))
}

fn turn_start_payload(
    conn: &rusqlite::Connection,
    thread_id: &str,
    message_id: &str,
) -> Option<Value> {
    conn.query_row(
        "SELECT payload_json FROM orchestration_events
         WHERE stream_id = ?1 AND event_type = 'thread.turn-start-requested'
           AND json_extract(payload_json, '$.messageId') = ?2
         ORDER BY rowid DESC LIMIT 1",
        params![thread_id, message_id],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
}

fn payload_claude_permission_mode(payload: Option<&Value>) -> Option<&'static str> {
    payload
        .and_then(|value| value.pointer("/providerOptions/claudeAgent/permissionMode"))
        .and_then(Value::as_str)
        .and_then(parse_permission_mode)
}

fn payload_claude_max_thinking_tokens(payload: Option<&Value>) -> Option<u64> {
    payload
        .and_then(|value| value.pointer("/providerOptions/claudeAgent/maxThinkingTokens"))
        .and_then(Value::as_u64)
}

fn payload_claude_enable_artifacts(payload: Option<&Value>) -> Option<bool> {
    payload
        .and_then(|value| value.pointer("/providerOptions/claudeAgent/enableArtifacts"))
        .and_then(Value::as_bool)
}

fn payload_claude_environment(payload: Option<&Value>) -> Option<Value> {
    payload
        .and_then(|value| value.pointer("/providerOptions/claudeAgent/environment"))
        .filter(|value| value.is_object())
        .cloned()
}

fn run_turn(
    thread_id: &str,
    message_id: &str,
    text: &str,
    cwd: &str,
    explicit_turn_id: Option<String>,
    overrides: ClaudeTurnOverrides,
    cancelled: Arc<AtomicBool>,
) -> Result<(), WsErr> {
    let conn = open_state_rw()?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| err(e.to_string()))?;
    let projection_session: Option<String> = conn
        .query_row(
            "SELECT provider_thread_id FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let session_runtime_mode: String = conn
        .query_row(
            "SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "full-access".to_string());
    let turn_runtime_mode = overrides
        .runtime_mode
        .clone()
        .unwrap_or(session_runtime_mode);
    let stored_model_selection: Value = conn
        .query_row(
            "SELECT model_selection_json FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or(Value::Null);
    let stored_interaction_mode: String = conn
        .query_row(
            "SELECT interaction_mode FROM projection_threads WHERE thread_id = ?1",
            params![thread_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "default".to_string());
    let requested_interaction_mode = overrides
        .interaction_mode
        .clone()
        .unwrap_or(stored_interaction_mode);
    let turn_start_payload = turn_start_payload(&conn, thread_id, message_id);
    let requested_permission_mode = if overrides.permission_mode.is_some() {
        overrides
            .permission_mode
            .as_deref()
            .and_then(parse_permission_mode)
    } else {
        payload_claude_permission_mode(turn_start_payload.as_ref())
    };
    let configured_turn_permission_mode =
        configured_permission_mode(&turn_runtime_mode, requested_permission_mode);
    let max_thinking_tokens = overrides
        .max_thinking_tokens
        .or_else(|| payload_claude_max_thinking_tokens(turn_start_payload.as_ref()));
    let enable_artifacts = effective_claude_enable_artifacts(
        overrides
            .enable_artifacts
            .or_else(|| payload_claude_enable_artifacts(turn_start_payload.as_ref())),
    );
    let transient_environment = if overrides.environment.is_some() {
        None
    } else {
        crate::orchestration_engine::take_transient_claude_environment(thread_id, message_id)
    };
    let explicit_environment_value = overrides
        .environment
        .clone()
        .or(transient_environment)
        .or_else(|| payload_claude_environment(turn_start_payload.as_ref()));
    let explicit_environment = explicit_environment_value
        .as_ref()
        .map(|value| {
            parse_claude_environment(value)
                .ok_or_else(|| err("invalid Claude provider environment override"))
        })
        .transpose()?;
    let model_selection = overrides
        .model_selection
        .clone()
        .unwrap_or(stored_model_selection);
    let stored_session = match crate::orchestration_engine::synchronize_claude_launch_binding(
        &conn,
        thread_id,
        Some(&model_selection),
        &iso_now_ms(),
    )? {
        crate::orchestration_engine::ClaudeRuntimeBinding::NotApplicable => projection_session
            .or_else(|| {
                crate::provider_resume::imported_session_id(&conn, thread_id, "claudeAgent")
            }),
        crate::orchestration_engine::ClaudeRuntimeBinding::Authoritative(cursor) => {
            projection_session.or(cursor)
        }
    };
    let selected_model = selected_claude_model(&model_selection);
    let selected_effort = selected_claude_effort(&model_selection);
    let selected_settings = selected_claude_settings(&model_selection);
    let cwd = if !cwd.is_empty() && std::path::Path::new(cwd).is_dir() {
        cwd.to_string()
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".to_string())
    };
    let instance_id = model_selection.get("instanceId").and_then(Value::as_str);
    let binary_path = claude_binary_for_instance(instance_id, overrides.binary_path.as_deref());
    let account_plan = claude_account_plan_with_environment(
        instance_id,
        overrides.home_path.as_deref(),
        explicit_environment,
    );
    let spawn_settings = spawn_fixed_claude_settings(&selected_settings);
    let spawn_effort = selected_effort.as_deref().filter(|effort| *effort == "max");
    let launch_key = claude_launch_key(
        &binary_path,
        account_plan.home_path.as_deref(),
        &account_plan.environment_fingerprint,
        &cwd,
        &turn_runtime_mode,
        spawn_effort,
        &spawn_settings,
        instance_id,
        enable_artifacts,
        requested_permission_mode,
        max_thinking_tokens,
    );

    let turn_id = explicit_turn_id.unwrap_or_else(uuid_v4);
    let assistant_msg_id = uuid_v4();
    let now = iso_now_ms();
    let mut plan_source = crate::acp_runner::adopt_or_insert_turn(
        &conn,
        thread_id,
        &turn_id,
        message_id,
        &assistant_msg_id,
        &now,
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO projection_thread_sessions (thread_id, status, provider_name, provider_session_id, provider_thread_id, active_turn_id, last_error, updated_at, runtime_mode) VALUES (?1, 'running', 'claudeAgent', NULL, ?2, ?3, NULL, ?4, COALESCE((SELECT runtime_mode FROM projection_thread_sessions WHERE thread_id = ?1), 'full-access'))",
        params![thread_id, stored_session, turn_id, now],
    )
    .map_err(|e| err(format!("session start: {e}")))?;
    session_set_event(
        &conn,
        thread_id,
        &json!({"threadId": thread_id, "status": "running", "providerName": "claudeAgent", "activeTurnId": turn_id, "runtimeMode": turn_runtime_mode, "lastError": null, "updatedAt": now}),
    )?;
    if !crate::orchestration_engine::usage_limit_provider_turn_started(
        &conn, thread_id, &turn_id,
    ) {
        return Ok(());
    }

    let parked = take_parked(thread_id, &launch_key);
    let fresh = parked.is_none();
    let fresh_session = parked
        .as_ref()
        .is_none_or(|parked| parked.lifecycle_generation.is_none());
    let (parked, session_generation) = if fresh_session {
        match crate::orchestration_engine::provider_session_started(
            &conn,
            thread_id,
            "claudeAgent",
            &turn_runtime_mode,
            &now,
        ) {
            Ok(generation) => (parked, Some(generation)),
            Err(error) => {
                if let Some(parked) = parked {
                    drop_parked(parked);
                }
                return Err(error);
            }
        }
    } else {
        let generation =
            crate::orchestration_engine::current_provider_lifecycle_generation(&conn, thread_id);
        (parked, generation)
    };
    let mut last_fast_mode_signature = parked
        .as_ref()
        .and_then(|parked| parked.fast_mode_signature.clone());
    let mut last_result_uuid = parked
        .as_ref()
        .and_then(|parked| parked.last_result_uuid.clone());
    let mut known_background_task_ids = parked
        .as_ref()
        .map(|parked| parked.known_background_task_ids.clone())
        .unwrap_or_default();
    let mut terminal_task_ids = parked
        .as_ref()
        .map(|parked| parked.terminal_task_ids.clone())
        .unwrap_or_default();
    let mut task_state = parked
        .as_ref()
        .map(|parked| parked.task_state.clone())
        .unwrap_or_default();
    let mut warned_unhandled_sdk_kinds = parked
        .as_ref()
        .map(|parked| parked.warned_unhandled_sdk_kinds.clone())
        .unwrap_or_default();
    let mut monitor_cursor = crate::claude_monitor::MonitorCursor::default();
    let turn_started_at = {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        crate::claude_monitor::iso_from_ms(now.as_millis() as i64)
    };
    let (
        mut child,
        stdin,
        reader,
        mut session_id,
        initial_cache_observation,
        initial_token_accounting,
        initial_last_known_token_usage,
        process_base_permission_mode,
        process_spawn_permission_mode,
        first_turn_spawn_mode_authoritative,
        process_last_interaction_mode,
        session_discovery,
        mut current_flag_state,
        mut current_api_model,
        mut context_usage_state,
    ) = if let Some(parked) = parked {
        (
            parked.child,
            parked.stdin,
            parked.reader,
            parked.session_id.or_else(|| stored_session.clone()),
            parked.cache_observation,
            parked.token_accounting,
            parked.last_known_token_usage,
            parked.base_permission_mode,
            parked.spawn_permission_mode,
            parked.first_turn_spawn_mode_authoritative,
            parked.last_interaction_mode,
            parked.discovery,
            parked.flag_state,
            parked.api_model,
            parked.context_usage,
        )
    } else {
        let (child, stdin_raw, reader) = spawn_claude(
            &cwd,
            &binary_path,
            &account_plan,
            configured_turn_permission_mode,
            max_thinking_tokens,
            Some(enable_artifacts),
            selected_model.as_deref(),
            selected_effort.as_deref(),
            Some(&selected_settings),
            stored_session.as_deref(),
            Some(thread_id),
            instance_id,
        )?;
        let stdin = Arc::new(Mutex::new(stdin_raw));
        let init = initialize_cli(&stdin, &reader)?;
        let discovery = new_session_discovery(
            &init,
            instance_id,
            &binary_path,
            &account_plan,
            &cwd,
            enable_artifacts,
        );
        prime_session_agents_cache(&discovery);
        let mut fresh_token_accounting = ClaudeTokenAccounting::default();
        if stored_session.is_some() {
            fresh_token_accounting.mark_resumed_process();
        }
        (
            child,
            stdin,
            reader,
            stored_session.clone(),
            None,
            fresh_token_accounting,
            None,
            configured_turn_permission_mode.map(str::to_string),
            spawn_permission_mode(configured_turn_permission_mode),
            true,
            None,
            discovery,
            selected_claude_flag_state(&model_selection),
            selected_model.clone(),
            ClaudeContextUsageState::initial(selected_model.as_deref(), &selected_settings),
        )
    };

    let is_compaction = is_claude_compaction_command(text);
    // Model selection is not spawn-fixed upstream: an established streaming
    // session switches through the SDK control channel and keeps its native
    // context. Compaction deliberately leaves the established model untouched.
    let mut api_model_changed = false;
    if !is_compaction {
        if let Some(model) = selected_model.as_deref() {
            if current_api_model.as_deref() != Some(model) {
                set_model(&stdin, &reader, model)?;
                current_api_model = Some(model.to_string());
                api_model_changed = true;
            }
        }
    }
    if api_model_changed {
        context_usage_state.reset_for_model(selected_model.as_deref(), &selected_settings);
    }
    let effective_interaction_mode = if is_compaction {
        process_last_interaction_mode
            .clone()
            .unwrap_or_else(|| "default".to_string())
    } else {
        requested_interaction_mode.clone()
    };
    if !is_compaction {
        if let Some(mode) = desired_permission_mode(
            &effective_interaction_mode,
            process_base_permission_mode.as_deref(),
            process_last_interaction_mode.as_deref(),
        ) {
            let can_skip_redundant_spawn_mode_request =
                first_turn_spawn_mode_authoritative && mode == process_spawn_permission_mode;
            if !can_skip_redundant_spawn_mode_request {
                set_permission_mode(&stdin, &reader, mode)?;
            }
        }
    }

    let requested_flag_state = selected_claude_flag_state(&model_selection);
    let (thinking_update, combined_update) =
        claude_flag_settings_updates(&current_flag_state, &requested_flag_state);
    if let Some(update) = thinking_update {
        apply_flag_settings(&stdin, &reader, update)?;
    }
    if let Some(update) = combined_update {
        apply_flag_settings(&stdin, &reader, update)?;
    }
    current_flag_state = requested_flag_state;

    let prompt_text = if fresh && stored_session.is_none() {
        format!("{}{}", crate::harness_policy::first_prompt_prefix(), text)
    } else {
        text.to_string()
    };
    let attachments = crate::provider_attachments::message_attachments(thread_id, message_id)?;
    let content = claude_content_blocks(&prompt_text, &attachments)?;
    let pending_steers = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    {
        let mut map = RUNNING.lock().map_err(|_| err("running map"))?;
        map.insert(
            thread_id.to_string(),
            RunningTurn {
                stdin: stdin.clone(),
                cancelled: cancelled.clone(),
                pending_steers: pending_steers.clone(),
                discovery: session_discovery.clone(),
            },
        );
    }

    let login_refreshable =
        claude_login_is_refreshable(&claude_child_environment_base(&account_plan));
    let mut usage_windows = json!({"windows": {}});
    let mut assistant_error: Option<ClaudeAssistantError> = None;
    let mut turn_error_message: Option<String> = None;
    let mut edge_attempt = 0usize;
    let mut auth_refresh_retried = false;
    let mut tracked_tasks: HashMap<String, crate::claude_tasks::TrackedTask> = HashMap::new();
    let mut pending_tools: HashMap<String, (String, Value)> = HashMap::new();
    let mut streaming_tools: HashMap<ClaudeStreamingToolKey, ClaudeStreamingToolUse> = HashMap::new();
    let mut todo_input_fingerprints: HashMap<String, String> = HashMap::new();
    let mut final_usage: Option<Value> = None;
    let mut final_result_frame: Option<Value> = None;
    let mut settlement_metrics: Option<(f64, f64)> = None;
    let mut latest_assistant_model: Option<String> = None;
    let mut latest_assistant_message_id: Option<String> = None;
    let cache_process_id = child.id().to_string();
    let mut cache_request_started_at: Option<(String, String)> = None;
    let mut token_accounting = initial_token_accounting;
    token_accounting.begin_turn();
    let mut last_known_token_usage = initial_last_known_token_usage;
    let mut retried_processed_tokens = 0.0;
    let mut retried_cache_read_tokens = 0.0;
    let mut cache_observation = if api_model_changed {
        claude_cache_for_model(initial_cache_observation, current_api_model.as_deref())
    } else {
        initial_cache_observation
    };
    let mut compaction_in_progress = false;
    let mut token_usage_state = "current";
    let mut compaction_message_id: Option<String> = None;
    let mut streamed_text_in_msg = false;
    let result = (|| -> Result<String, WsErr> {
        if cancelled.load(Ordering::SeqCst) {
            return Err(err("Claude turn was cancelled before prompt dispatch."));
        }
        write_line(&stdin, &user_message(content.clone()))?;
        loop {
            let Some(v) = read_json_line(&reader)? else {
                return Err(err("claude exited before turn result"));
            };
            let base_type = v.get("type").and_then(Value::as_str).unwrap_or("unknown");
            if matches!(base_type, "stream_event" | "assistant" | "control_request")
                || (base_type == "result" && v["is_error"] != true)
            {
                plan_source.started(&conn, thread_id);
            }
            let durable_session = base_type != "system"
                || !matches!(
                    v.get("subtype").and_then(Value::as_str),
                    Some("hook_started" | "hook_progress" | "hook_response")
                );
            if durable_session {
                if let Some(sid) = v
                    .get("session_id")
                    .and_then(Value::as_str)
                    .filter(|sid| !sid.is_empty())
                {
                    token_accounting.observe_session_identity(sid);
                }
            }
            // Hot path: partial streaming deltas bypass per-token forensics DB
            // writes so the first word reaches the client in sub-millisecond
            // time; the subsequent `assistant` frame persists full forensics.
            if base_type == "stream_event" {
                let ev_type = v
                    .pointer("/event/type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ev_type == "message_start" {
                    streamed_text_in_msg = false;
                    if let Some(message_id) = v
                        .pointer("/event/message/id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|message_id| !message_id.is_empty())
                    {
                        cache_request_started_at =
                            Some((message_id.to_string(), iso_now_ms()));
                    }
                } else if ev_type == "content_block_start" {
                    if let (Some(index), Some(block)) = (
                        v.pointer("/event/index").and_then(Value::as_i64),
                        v.pointer("/event/content_block"),
                    ) {
                        if let Some((index, tool)) = claude_track_streamed_tool_start(
                            &mut task_state,
                            &mut pending_tools,
                            thread_id,
                            &v,
                            index,
                            block,
                        ) {
                            claude_emit_tool_item_started(
                                &conn,
                                &task_state,
                                thread_id,
                                &turn_id,
                                &index.0,
                                &tool,
                            );
                            claude_emit_todo_tasks_update(
                                &conn,
                                thread_id,
                                &turn_id,
                                &tool.tool_use_id,
                                &tool.tool_name,
                                &tool.input,
                                &mut todo_input_fingerprints,
                            );
                            streaming_tools.insert(index, tool);
                        }
                    }
                } else if ev_type == "content_block_delta" {
                    if let Some(event) = v.get("event") {
                        let update = claude_apply_streamed_tool_delta(
                            &mut streaming_tools,
                            &mut task_state,
                            &mut pending_tools,
                            &mut todo_input_fingerprints,
                            thread_id,
                            &v,
                            event,
                        );
                        if update.parsed {
                            if let Some((key, tool)) = update.item_updated.as_ref() {
                                claude_emit_tool_item_updated(
                                    &conn,
                                    &task_state,
                                    thread_id,
                                    &turn_id,
                                    &key.0,
                                    tool,
                                );
                            }
                            if let Some(payload) = update.todo_payload {
                                let _ = append_activity(
                                    &conn,
                                    thread_id,
                                    &turn_id,
                                    "info",
                                    "turn.tasks.updated",
                                    "Task list updated",
                                    &payload,
                                );
                            }
                        }
                    }
                }
                if ev_type == "content_block_delta"
                    && v.pointer("/event/delta/type").and_then(Value::as_str) == Some("text_delta")
                {
                    if let Some(delta_text) =
                        v.pointer("/event/delta/text").and_then(Value::as_str)
                    {
                        if !delta_text.is_empty() {
                            let _ = append_assistant_text(
                                &conn,
                                thread_id,
                                &assistant_msg_id,
                                &turn_id,
                                delta_text,
                                true,
                            );
                            streamed_text_in_msg = true;
                        }
                    }
                }
                continue;
            }
            {
                // Durable forensics feed: the raw stream event exactly as the
                // CLI emitted it, typed by type[/subtype].
                let subtype = v.get("subtype").and_then(Value::as_str);
                let event_type = match subtype {
                    Some(st) if !st.is_empty() => format!("{base_type}.{st}"),
                    _ => base_type.to_string(),
                };
                crate::orchestration_engine::persist_runtime_event(
                    thread_id,
                    Some(&turn_id),
                    &event_type,
                    &v,
                );
            }
            // Not in the SDK's declared message union; it carries no
            // transcript content. Once a queued command leaves "queued" the
            // model has the steer (or the CLI dropped it) — ported from
            // upstream handleCommandLifecycleMessage.
            if v.get("type").and_then(Value::as_str) == Some("command_lifecycle") {
                let state = v.get("state").and_then(Value::as_str).unwrap_or("");
                if state != "queued" {
                    if let Some(uuid) = v.get("command_uuid").and_then(Value::as_str) {
                        if let Ok(mut set) = pending_steers.lock() {
                            set.remove(uuid);
                        }
                    }
                }
                continue;
            }
            if v.get("rate_limit_info").is_some()
                || v.get("type").and_then(Value::as_str) == Some("rate_limit_info")
            {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                crate::provider_usage::persist("claudeAgent", instance_id, &v);
                if let Some(next) =
                    crate::usage_limit::claude_usage_limit_windows(&usage_windows, &v, now_ms)
                {
                    usage_windows = next;
                }
            }
            match v.get("type").and_then(Value::as_str).unwrap_or("") {
                "system" => {
                    let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
                    if subtype == "thinking_tokens" || is_quiet_claude_system_subtype(subtype) {
                        // Benign Claude telemetry and bookkeeping never reach the timeline.
                    } else if let Some(warning) = claude_data_warning(subtype) {
                        append_claude_runtime_warning(&conn, thread_id, &turn_id, warning, None);
                    } else if subtype == "init" {
                        // A fresh CLI process establishes the fast-mode baseline;
                        // upstream resets the dedupe signature here even when init
                        // carries no fast-mode fields.
                        last_fast_mode_signature = None;
                        let configured = context_window_configured_payload(&selected_settings);
                        let _ = append_activity(
                            &conn,
                            thread_id,
                            &turn_id,
                            "info",
                            "context-window.configured",
                            "Context window configured",
                            &configured,
                        );
                        if let Some((signature, payload)) = fast_mode_state_report(&v) {
                            last_fast_mode_signature = Some(signature);
                            append_fast_mode_state_activity(thread_id, &turn_id, &payload);
                        }
                        if let Some(tools) = v.get("tools").and_then(Value::as_array) {
                            if let Ok(mut discovery) = session_discovery.lock() {
                                discovery.init_tool_names = Some(
                                    tools
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string)
                                        .collect(),
                                );
                            }
                        }
                        if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
                            session_id = Some(sid.to_string());
                            let _ = set_session(
                                &conn,
                                thread_id,
                                "running",
                                Some(&turn_id),
                                None,
                                Some(sid),
                            );
                            let _ = crate::orchestration_engine::record_claude_session_cursor(
                                &conn,
                                thread_id,
                                sid,
                                &iso_now_ms(),
                            );
                        }
                    } else if subtype == "api_retry" {
                        if let Some((message, detail)) = claude_api_retry_warning(&v) {
                            append_claude_runtime_warning(
                                &conn,
                                thread_id,
                                &turn_id,
                                &message,
                                Some(&detail),
                            );
                        }
                    } else if subtype == "commands_changed" {
                        if let Some(commands) = v.get("commands").and_then(Value::as_array) {
                            if let Ok(mut discovery) = session_discovery.lock() {
                                discovery.commands = normalize_claude_commands(commands);
                            }
                        }
                    } else if subtype == "status" {
                        let compacting =
                            v.get("status").and_then(Value::as_str) == Some("compacting");
                        if compacting && !compaction_in_progress {
                            compaction_in_progress = true;
                            let _ = append_activity(
                                &conn,
                                thread_id,
                                &turn_id,
                                "info",
                                "context-compaction",
                                "Compacting context",
                                &json!({
                                    "itemType": "context_compaction",
                                    "status": "inProgress",
                                }),
                            );
                        }
                        let _ = set_session(
                            &conn,
                            thread_id,
                            if compacting { "waiting" } else { "running" },
                            Some(&turn_id),
                            None,
                            session_id.as_deref(),
                        );
                    } else if subtype == "compact_boundary" {
                        compaction_in_progress = false;
                        compaction_message_id = None;
                        token_usage_state = "skip-compaction-call";
                        // A boundary discards the pre-compaction cache prefix;
                        // request rows after it must not describe that expired
                        // context as warm.
                        cache_observation = None;
                        cache_request_started_at = None;
                        last_known_token_usage = None;
                        let _ = append_activity(
                            &conn,
                            thread_id,
                            &turn_id,
                            "info",
                            "context-compaction",
                            "Context compacted manually",
                            &json!({
                                "state": "compacted",
                                "detail": v.clone(),
                            }),
                        );
                    } else if subtype == "informational" {
                        // Upstream `case "informational"`: `info` lines and an
                        // unblocking Stop hook's feedback stay out of the
                        // transcript; warnings and blocking Stop feedback show.
                        if let Some(content) = claude_informational_warning(&v) {
                            append_claude_runtime_warning(
                                &conn,
                                thread_id,
                                &turn_id,
                                content,
                                Some(&v),
                            );
                        }
                    } else if subtype == "model_refusal_no_fallback" {
                        // Nothing was retried: the reply ends here, so the
                        // refusal text has to explain why.
                        if let Some(content) = claude_model_refusal_warning(&v) {
                            append_claude_runtime_warning(
                                &conn,
                                thread_id,
                                &turn_id,
                                content,
                                Some(&v),
                            );
                        }
                    } else if subtype == "permission_denied" {
                        let warning = claude_permission_denied_warning(&v);
                        append_claude_runtime_warning(
                            &conn,
                            thread_id,
                            &turn_id,
                            &warning,
                            Some(&v),
                        );
                    } else if subtype == "background_tasks_changed" {
                        claude_handle_background_tasks_changed(
                            &conn,
                            thread_id,
                            &turn_id,
                            &mut task_state,
                            &mut known_background_task_ids,
                            &terminal_task_ids,
                            &pending_tools,
                            &v,
                        );
                    } else if subtype == "task_started" {
                        claude_handle_task_started(
                            &conn,
                            thread_id,
                            &turn_id,
                            &mut task_state,
                            &mut terminal_task_ids,
                            &pending_tools,
                            &v,
                        );
                    } else if subtype == "task_updated" {
                        claude_handle_task_updated(
                            &conn,
                            thread_id,
                            &turn_id,
                            &mut task_state,
                            &mut terminal_task_ids,
                            &mut known_background_task_ids,
                            &v,
                        );
                    } else if subtype == "task_progress" || subtype == "task_notification" {
                        claude_handle_task_progress_or_notification(
                            &conn,
                            thread_id,
                            &turn_id,
                            &mut task_state,
                            &mut terminal_task_ids,
                            &mut known_background_task_ids,
                            &pending_tools,
                            &v,
                            subtype == "task_notification",
                        );
                    } else if !is_known_claude_system_subtype(subtype) {
                        // Kinds this adapter does not model are Claude's own
                        // bookkeeping or features newer than the adapter: Claude
                        // Code does not show them either, so they go to the
                        // server log at most once per kind instead of the
                        // transcript, where they would split the streamed reply.
                        let kind = format!("system:{subtype}");
                        if warned_unhandled_sdk_kinds.insert(kind.clone()) {
                            eprintln!(
                                "claude.sdk.unhandled_kind kind={kind} message=Unhandled Claude system message subtype '{subtype}'."
                            );
                        }
                    }
                }
                "assistant" => {
                    let subagent_frame = v
                        .get("parent_tool_use_id")
                        .is_some_and(|parent| !parent.is_null());
                    if !subagent_frame {
                        if let Some(error) = claude_assistant_error_from_frame(&v, edge_attempt) {
                            assistant_error = Some(error);
                        }
                        if v.get("error").and_then(Value::as_str) == Some("rate_limit") {
                            if let Some(params) = v.get("api_error_params") {
                                let now_ms = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                if let Some(next) =
                                    crate::usage_limit::claude_usage_limit_windows(
                                        &usage_windows,
                                        params,
                                        now_ms,
                                    )
                                {
                                    usage_windows = next;
                                }
                            }
                        }
                        if let Some(model) = v
                            .pointer("/message/model")
                            .and_then(Value::as_str)
                            .filter(|model| !model.trim().is_empty())
                        {
                            latest_assistant_model = Some(model.trim().to_string());
                        }
                        if let Some(message_id) = v
                            .pointer("/message/id")
                            .and_then(Value::as_str)
                            .or_else(|| v.get("request_id").and_then(Value::as_str))
                            .or_else(|| v.get("uuid").and_then(Value::as_str))
                            .filter(|message_id| !message_id.trim().is_empty())
                        {
                            latest_assistant_message_id = Some(message_id.trim().to_string());
                        }
                        if let Some(usage) = v
                            .pointer("/message/usage")
                            .filter(|usage| usage.is_object())
                        {
                            let usage_is_current = claude_usage_is_current_after_compaction(
                                &mut token_usage_state,
                                &mut compaction_message_id,
                                &latest_assistant_message_id,
                            );
                            let max_tokens = context_usage_state
                                .effective_budget(&selected_settings, selected_model.as_deref());
                            let normalized_usage =
                                normalize_claude_context_usage(Some(usage), max_tokens);
                            let request_total = normalized_usage.as_ref().and_then(|payload| {
                                payload
                                    .get("totalProcessedTokens")
                                    .or_else(|| payload.get("usedTokens"))
                                    .and_then(Value::as_f64)
                            });
                            let cache_read_tokens = usage
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_f64)
                                .filter(|value| value.is_finite())
                                .map(|value| value.max(0.0))
                                .unwrap_or(0.0);
                            let added_tokens = token_accounting.record_request_usage(
                                latest_assistant_message_id.as_deref(),
                                request_total,
                                cache_read_tokens,
                            );
                            if added_tokens > 0.0 && usage_is_current {
                                let cache_reference_at = cache_request_started_at
                                    .as_ref()
                                    .and_then(|(started_message_id, at)| {
                                        (Some(started_message_id.as_str())
                                            == latest_assistant_message_id.as_deref())
                                        .then_some(at.as_str())
                                    });
                                let previous_cache = cache_observation.clone();
                                if let Some(observation) = claude_cache_observation(
                                    latest_assistant_model
                                        .as_deref()
                                        .or(selected_model.as_deref()),
                                    session_id.as_deref(),
                                    Some(cache_process_id.as_str()),
                                    latest_assistant_message_id.as_deref(),
                                    Some(usage),
                                    cache_reference_at,
                                    previous_cache.as_ref(),
                                ) {
                                    cache_observation = Some(observation);
                                }
                            }
                            if usage_is_current {
                                if let Some(usage_map) = usage.as_object() {
                                    emit_claude_context_usage_warnings(
                                        &conn,
                                        thread_id,
                                        &turn_id,
                                        &mut context_usage_state.emitted_context_usage_warnings,
                                        usage_map,
                                        Some(max_tokens),
                                    );
                                }
                                if let Some(normalized) = normalized_usage {
                                    let mut payload = without_processed_token_total(normalized);
                                    if let Some(object) = payload.as_object_mut() {
                                        object.insert("provider".to_string(), json!("claudeAgent"));
                                        object.insert("tokenAccountingVersion".to_string(), json!(1));
                                        if token_accounting.baseline_known {
                                            object.insert(
                                                "totalProcessedTokens".to_string(),
                                                json_token_number(
                                                    token_accounting.processed_token_total,
                                                ),
                                            );
                                        }
                                        if let Some(cache) = cache_observation.as_ref() {
                                            object.insert("claudeCache".to_string(), cache.clone());
                                        }
                                    }
                                    last_known_token_usage = Some(payload.clone());
                                    let _ = append_activity(
                                        &conn,
                                        thread_id,
                                        &turn_id,
                                        "info",
                                        "context-window.updated",
                                        "Context window updated",
                                        &payload,
                                    );
                                }
                            }
                        }
                    }
                    let parts = v.pointer("/message/content").and_then(Value::as_array);
                    let text_out: String = parts
                        .map(|parts| {
                            parts
                                .iter()
                                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                                .filter_map(|p| p.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default();
                    if !text_out.is_empty() && !streamed_text_in_msg {
                        let _ = append_assistant_text(
                            &conn,
                            thread_id,
                            &assistant_msg_id,
                            &turn_id,
                            &text_out,
                            true,
                        );
                    }
                    streamed_text_in_msg = false;
                    if let Some(parts) = parts {
                        for block in parts {
                            let block_type =
                                block.get("type").and_then(Value::as_str).unwrap_or("");
                            if matches!(
                                block_type,
                                "tool_use" | "server_tool_use" | "mcp_tool_use"
                            ) {
                                if let Some((key, tool)) = claude_track_complete_frame_tool(
                                    &mut task_state,
                                    &mut streaming_tools,
                                    &v,
                                    block,
                                ) {
                                    claude_emit_tool_item_started(
                                        &conn,
                                        &task_state,
                                        thread_id,
                                        &turn_id,
                                        &key.0,
                                        &tool,
                                    );
                                }
                            }
                            if block_type != "tool_use" {
                                continue;
                            }
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let input = block.get("input").cloned().unwrap_or(json!({}));
                            if let Some(id) = block.get("id").and_then(Value::as_str) {
                                pending_tools.insert(id.to_string(), (name.clone(), input.clone()));
                                if let Some(parent_tool_use_id) = v
                                    .get("parent_tool_use_id")
                                    .and_then(Value::as_str)
                                    .filter(|parent| !parent.is_empty())
                                {
                                    let resolved_parent = claude_resolve_subagent_tool_use_id(
                                        &task_state,
                                        parent_tool_use_id,
                                    );
                                    if task_state.run_history.contains_key(&resolved_parent) {
                                        task_state
                                            .tool_owners
                                            .insert(id.to_string(), resolved_parent);
                                    }
                                }
                                // Upstream #2349: a Task tool call spawns a
                                // subagent — mirror it as a native child thread
                                // so it appears in the Subagents pane.
                                if name == "Task" || name == "Agent" {
                                    let desc = input
                                        .get("description")
                                        .and_then(Value::as_str)
                                        .or_else(|| {
                                            input.get("subagent_type").and_then(Value::as_str)
                                        })
                                        .unwrap_or("Task subagent");
                                    let _ = claude_ensure_subagent_run(
                                        &mut task_state,
                                        thread_id,
                                        id,
                                        Some(desc),
                                        Some(input.clone()),
                                    );
                                }
                                // Work that started after a steer was queued
                                // would otherwise hold it until it returns
                                // (upstream: releaseForegroundWorkForSteer on
                                // task start while hasPendingSteer).
                                let steer_pending = pending_steers
                                    .lock()
                                    .map(|set| !set.is_empty())
                                    .unwrap_or(false);
                                if steer_pending {
                                    background_foreground_work(&stdin, Some(id));
                                }
                            }
                            if name == "TodoWrite" {
                                claude_emit_todo_tasks_update(
                                    &conn,
                                    thread_id,
                                    &turn_id,
                                    block.get("id").and_then(Value::as_str).unwrap_or(""),
                                    &name,
                                    &input,
                                    &mut todo_input_fingerprints,
                                );
                            }
                        }
                    }
                }
                "user" => {
                    // Tool results arrive as user-type frames; the task tools
                    // (TaskCreate/Update/Get/List) update the tracked map and
                    // re-emit the whole list, mirroring upstream.
                    if let Some(parts) = v.pointer("/message/content").and_then(Value::as_array) {
                        for block in parts {
                            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                                continue;
                            }
                            let Some(use_id) = block.get("tool_use_id").and_then(Value::as_str)
                            else {
                                continue;
                            };
                            let is_error =
                                block.get("is_error").and_then(Value::as_bool) == Some(true);
                            let content = block.get("content").cloned().unwrap_or(Value::Null);
                            if let Some((key, tool)) =
                                claude_take_in_flight_tool(&mut streaming_tools, use_id)
                            {
                                let is_subagent_launch =
                                    tool.tool_name == "Task" || tool.tool_name == "Agent";
                                let settled_status = if is_subagent_launch {
                                    task_state.settled_tool_use_ids.get(use_id).cloned()
                                } else {
                                    None
                                };
                                let agent_state = settled_status
                                    .as_deref()
                                    .filter(|status| *status != "completed");
                                if claude_tool_emits_item_activity(&tool) {
                                    let data =
                                        claude_tool_lifecycle_data(&tool, Some(block), agent_state);
                                    let updated_status =
                                        if is_error { "failed" } else { "inProgress" };
                                    append_claude_tool_item_activity(
                                        &conn,
                                        &task_state,
                                        thread_id,
                                        &turn_id,
                                        &key.0,
                                        "tool.updated",
                                        &tool,
                                        updated_status,
                                        data.clone(),
                                    );
                                    let completed_status =
                                        if is_error { "failed" } else { "completed" };
                                    let completed_data = if let Some(buffered) =
                                        claude_buffered_tool_output_from_result(
                                            &tool.item_type,
                                            block,
                                        )
                                    {
                                        claude_merge_buffered_tool_output_data(data, &buffered)
                                    } else {
                                        data
                                    };
                                    append_claude_tool_item_activity(
                                        &conn,
                                        &task_state,
                                        thread_id,
                                        &turn_id,
                                        &key.0,
                                        "tool.completed",
                                        &tool,
                                        completed_status,
                                        completed_data,
                                    );
                                }
                            }
                            let Some((name, input)) = pending_tools.get(use_id).cloned() else {
                                continue;
                            };
                            if name == "Task" || name == "Agent" {
                                if let Some(run) = task_state.run_history.get(use_id).cloned() {
                                    let launch_status = v
                                        .get("tool_use_result")
                                        .and_then(|result| result.get("status"))
                                        .and_then(Value::as_str);
                                    if launch_status == Some("async_launched")
                                        || launch_status == Some("remote_launched")
                                    {
                                        let mut updated = run.clone();
                                        updated.background = true;
                                        claude_update_subagent_run(&mut task_state, updated);
                                        if let Some(task_id) = run.task_id.as_ref() {
                                            task_state.foreground_tasks.remove(task_id);
                                        }
                                    } else if task_state.runs.contains_key(use_id)
                                        && !run.background
                                        && (launch_status == Some("completed") || is_error)
                                    {
                                        let settled_status =
                                            if is_error { "failed" } else { "completed" };
                                        claude_settle_subagent_run(
                                            &mut task_state,
                                            &mut terminal_task_ids,
                                            use_id,
                                            settled_status,
                                        );
                                    }
                                }
                            }
                            if crate::claude_tasks::apply_tool_result(
                                &mut tracked_tasks,
                                &name,
                                &input,
                                &content,
                                is_error,
                            ) {
                                let payload = crate::claude_tasks::tracked_payload(&tracked_tasks);
                                if let Ok(c) = open_state_rw() {
                                    let _ = append_activity(
                                        &c,
                                        thread_id,
                                        &turn_id,
                                        "info",
                                        "turn.tasks.updated",
                                        "Task list updated",
                                        &payload,
                                    );
                                }
                            }
                            if name == "Workflow" && !is_error {
                                // Workflow launch detection, upstream ClaudeAdapter:
                                // structured result first, then text fallback.
                                let text = match &content {
                                    Value::String(t) => t.clone(),
                                    Value::Array(blocks) => blocks
                                        .iter()
                                        .filter(|b| {
                                            b.get("type").and_then(Value::as_str) == Some("text")
                                        })
                                        .filter_map(|b| b.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n"),
                                    other => serde_json::to_string(other).unwrap_or_default(),
                                };
                                let launch = crate::claude_workflow_script::parse_workflow_launch(&content)
                                    .or_else(|| {
                                        if text.is_empty() {
                                            None
                                        } else {
                                            crate::claude_workflow_script::parse_workflow_launch_from_text(&text)
                                        }
                                    });
                                if let Some(launch) = launch {
                                    let task_id = launch
                                        .get("taskId")
                                        .and_then(Value::as_str)
                                        .or_else(|| launch.get("runId").and_then(Value::as_str))
                                        .unwrap_or("")
                                        .to_string();
                                    if !task_id.is_empty() {
                                        if let Ok(c) = open_state_rw() {
                                            let _ = append_activity(
                                                &c,
                                                thread_id,
                                                &turn_id,
                                                "info",
                                                "task.updated",
                                                "Workflow launched",
                                                &json!({
                                                    "taskId": task_id,
                                                    "workflowRunId": launch.get("runId"),
                                                    "workflowScriptPath": launch.get("scriptPath"),
                                                }),
                                            );
                                        }
                                        if let Some(dir) =
                                            launch.get("transcriptDir").and_then(Value::as_str)
                                        {
                                            // Labels zip against journal start order; read
                                            // them from the persisted script when present.
                                            let labels = launch
                                                .get("scriptPath")
                                                .and_then(Value::as_str)
                                                .and_then(|p| std::fs::read_to_string(p).ok())
                                                .map(|s| crate::claude_workflow_script::ordered_agent_labels(&s))
                                                .unwrap_or_default();
                                            crate::claude_workflow_runtime::spawn_workflow_poller(
                                                thread_id.to_string(),
                                                turn_id.clone(),
                                                task_id,
                                                dir.to_string(),
                                                labels,
                                            );
                                        }
                                    }
                                }
                            }
                            pending_tools.remove(use_id);
                        }
                    }
                }
                "control_request" => {
                    let request_id = v
                        .get("request_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let subtype = v
                        .pointer("/request/subtype")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if subtype == "can_use_tool" && !request_id.is_empty() {
                        let request = v.get("request").cloned().unwrap_or(json!({}));
                        handle_can_use_tool(
                            &stdin,
                            &request,
                            &request_id,
                            thread_id,
                            &turn_id,
                            &turn_runtime_mode,
                            &cancelled,
                        )?;
                    }
                }
                "conversation_reset" => {
                    // Port of upstream `conversation_reset`: `/clear` keeps the
                    // live query but discards the conversation context, so all
                    // cache evidence is invalidated and request tracking starts
                    // fresh. The cumulative token total survives while the
                    // settled result baseline advances to it.
                    cache_observation = None;
                    cache_request_started_at = None;
                    if let Some(usage) = last_known_token_usage.take() {
                        last_known_token_usage = Some(without_claude_cache(usage));
                    }
                    token_accounting.reset_conversation();
                    compaction_message_id = None;
                }
                "result" => {
                    // Port of upstream `lastResultUuid`: a replayed result frame
                    // with the same non-empty uuid is dropped before it can touch
                    // retry, token accounting, cache observation, compaction state,
                    // or emitted completion. Missing/empty uuids never dedupe but
                    // still replace the stored identity, matching JS assignment.
                    if is_duplicate_result_uuid(
                        &mut last_result_uuid,
                        v.get("uuid").and_then(Value::as_str),
                    ) {
                        continue;
                    }
                    // Pending steers end with their turn: one the CLI still
                    // holds runs as its own next turn, where foreground work
                    // no longer delays it (upstream turn-end clear).
                    if let Ok(mut set) = pending_steers.lock() {
                        set.clear();
                    }
                    // Monitor notifications never reach the SDK stream; read
                    // them back from the session transcript when this turn was
                    // woken by one, upstream emitMonitorEvents.
                    if v.pointer("/origin/kind").and_then(Value::as_str)
                        == Some("task-notification")
                    {
                        if let Some(sid) = session_id.clone().or_else(|| stored_session.clone()) {
                            let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
                                .ok()
                                .filter(|v| !v.is_empty())
                                .unwrap_or_else(|| {
                                    let home = std::env::var("HOME").unwrap_or_default();
                                    format!("{home}/.claude")
                                });
                            let events = crate::claude_monitor::read_monitor_events(
                                &mut monitor_cursor,
                                &sid,
                                &config_dir,
                                &turn_started_at,
                            );
                            if !events.is_empty() {
                                if let Ok(c) = open_state_rw() {
                                    for event in events {
                                        let _ = append_activity(
                                            &c,
                                            thread_id,
                                            &turn_id,
                                            "warning",
                                            "monitor.event",
                                            &event.message,
                                            &json!({
                                                "type": "system",
                                                "subtype": "monitor_event",
                                                "task_id": event.task_id,
                                                "notificationId": event.id,
                                                "name": event.name,
                                                "output": event.output,
                                                "outcome": event.outcome,
                                                "createdAt": event.created_at,
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("");
                    // Capture the provider-reported result regardless of outcome;
                    // completion builds its cache/accounting payload once the
                    // turn settles.
                    final_result_frame = Some(v.clone());
                    if compaction_in_progress {
                        compaction_in_progress = false;
                        let _ = append_activity(
                            &conn,
                            thread_id,
                            &turn_id,
                            "error",
                            "context-compaction",
                            "Context compaction failed",
                            &json!({
                                "itemType": "context_compaction",
                                "status": "failed",
                            }),
                        );
                    }
                    let result_is_error =
                        v.get("is_error").and_then(Value::as_bool) == Some(true);
                    let result_message = v
                        .get("result")
                        .and_then(Value::as_str)
                        .or_else(|| v.pointer("/error/message").and_then(Value::as_str))
                        .unwrap_or("claude turn error")
                        .to_string();
                    let assistant_error_message =
                        assistant_error.as_ref().map(|error| error.message.clone());
                    let failure_message = assistant_error_message
                        .clone()
                        .unwrap_or_else(|| result_message.clone());
                    let edge_blocked_result = match assistant_error.as_ref() {
                        Some(error) => error.code == "edge_blocked",
                        None => subtype != "success" && is_edge_blocked_text(&result_message),
                    };
                    let completed_result =
                        subtype == "success" && !result_is_error && assistant_error.is_none();
                    let will_retry_edge = !completed_result
                        && !cancelled.load(Ordering::SeqCst)
                        && edge_blocked_result
                        && edge_attempt < edge_block_retry_delays_ms().len();
                    let will_retry_expired_login = !completed_result
                        && !cancelled.load(Ordering::SeqCst)
                        && !is_compaction
                        && !edge_blocked_result
                        && can_retry_expired_login(
                            assistant_error.as_ref(),
                            auth_refresh_retried,
                            login_refreshable,
                        );
                    if will_retry_edge || will_retry_expired_login {
                        // Retried legs are folded into the turn's accounting
                        // without advancing the result baseline, so the
                        // eventual settlement stays monotonic and does not
                        // double-count the failed leg.
                        let max_tokens = context_usage_state
                            .effective_budget(&selected_settings, selected_model.as_deref());
                        let leg = claude_result_leg_usage(
                            v.get("usage").filter(|value| value.is_object()),
                            max_tokens,
                        );
                        token_accounting.fold_retried_leg(
                            &leg,
                            &mut retried_processed_tokens,
                            &mut retried_cache_read_tokens,
                        );
                    } else {
                        let live_context_usage = read_claude_context_usage(
                            &stdin,
                            &reader,
                            &mut context_usage_state.control_enabled,
                        );
                        if let Some(live_usage) = live_context_usage.as_ref() {
                            context_usage_state.observe_live_context_usage(live_usage);
                            if positive_json_number(live_usage.get("rawMaxTokens")).is_none() {
                                context_usage_state
                                    .observe_result_context_window(v.get("modelUsage"));
                            }
                        } else {
                            context_usage_state.observe_result_context_window(v.get("modelUsage"));
                        }
                        let max_tokens = context_usage_state
                            .effective_budget(&selected_settings, selected_model.as_deref());
                        let leg = claude_result_leg_usage(
                            v.get("usage").filter(|value| value.is_object()),
                            max_tokens,
                        );
                        let settlement = token_accounting.settle_result_metrics(
                            completed_result,
                            true,
                            false,
                            &leg,
                            retried_processed_tokens,
                            retried_cache_read_tokens,
                        );
                        let total_processed_tokens = settlement.total_processed_tokens;
                        settlement_metrics = Some((
                            settlement.main_loop_tokens,
                            settlement.main_loop_cache_read_tokens,
                        ));
                        if token_usage_state == "skip-compaction-call" {
                            token_usage_state = "awaiting-fresh-assistant";
                        }
                        let snapshot = build_claude_turn_usage_snapshot(
                            token_usage_state,
                            token_accounting.baseline_known,
                            total_processed_tokens,
                            leg.snapshot.as_ref(),
                            last_known_token_usage.as_ref(),
                            live_context_usage.as_ref(),
                            Some(max_tokens),
                            cache_observation.as_ref(),
                        );
                        if let Some(snapshot) = snapshot {
                            append_context_window_payload_activity(
                                &conn,
                                thread_id,
                                &turn_id,
                                snapshot,
                                cache_observation.as_ref(),
                            );
                        }
                    }
                    // Results carry the fast mode state that actually served the
                    // request. Claude can refuse a requested speed, so publish
                    // each changed state/reason pair for the composer notice.
                    if let Some((signature, payload)) = fast_mode_state_report(&v) {
                        if last_fast_mode_signature.as_deref() != Some(signature.as_str()) {
                            last_fast_mode_signature = Some(signature);
                            append_fast_mode_state_activity(thread_id, &turn_id, &payload);
                        }
                    }
                    if completed_result {
                        break Ok("completed".to_string());
                    }
                    let msg = failure_message.clone();
                    if assistant_error.is_some() {
                        turn_error_message = assistant_error_message.clone();
                    }
                    // Edge block: keep the turn open and re-prompt the same
                    // live CLI after a backoff, mirroring upstream
                    // retryEdgeBlockedTurn. Interrupts and cancel stop it.
                    if edge_blocked_result && !cancelled.load(Ordering::SeqCst) {
                        let delays = edge_block_retry_delays_ms();
                        if edge_attempt < delays.len() {
                            // Retried legs drop their assistantError; the retry
                            // attempt only counts if the next leg fails.
                            assistant_error = None;
                            turn_error_message = None;
                            let delay = delays[edge_attempt];
                            edge_attempt += 1;
                            let attempt = edge_attempt;
                            let delay_seconds = (delay as f64 / 1000.0).ceil() as u64;
                            let warning = format!(
                                "Request retry {attempt}/{max_retries} in {delay_seconds}s (HTTP 403 Cloudflare block).",
                                max_retries = delays.len(),
                            );
                            let detail = json!({
                                "errorCode": "edge_blocked",
                                "attempt": attempt,
                            });
                            append_claude_runtime_warning(
                                &conn,
                                thread_id,
                                &turn_id,
                                &warning,
                                Some(&detail),
                            );
                            let mut waited = 0u64;
                            while waited < delay && !cancelled.load(Ordering::SeqCst) {
                                let step = (delay - waited).min(100);
                                std::thread::sleep(std::time::Duration::from_millis(step));
                                waited += step;
                            }
                            if cancelled.load(Ordering::SeqCst) {
                                break Err(err(msg));
                            }
                            if write_line(&stdin, &user_message(content.clone())).is_ok() {
                                continue;
                            }
                        }
                        let edge_message = assistant_error
                            .as_ref()
                            .map(|error| error.message.clone())
                            .unwrap_or_else(|| claude_edge_blocked_message(edge_attempt));
                        turn_error_message = Some(edge_message.clone());
                        emit_claude_terminal_failure_activity(
                            &conn,
                            thread_id,
                            &turn_id,
                            &v,
                            assistant_error.as_ref(),
                            cancelled.load(Ordering::SeqCst),
                        );
                        break Err(err(edge_message));
                    }
                    // Expired login: refresh the stored token through the
                    // official CLI, then re-prompt the same live CLI once.
                    // A second 401 fails the turn and retires the process
                    // through the assistant-error restart path.
                    if will_retry_expired_login {
                        auth_refresh_retried = true;
                        assistant_error = None;
                        turn_error_message = None;
                        match nudge_claude_token_refresh(
                            &binary_path,
                            &account_plan,
                            Some(enable_artifacts),
                            &cancelled,
                        ) {
                            Ok(()) => {}
                            Err(_) if cancelled.load(Ordering::SeqCst) => {}
                            Err(ClaudeAuthRefreshFailure::TimedOut) => {
                                eprintln!(
                                    "claude.auth_refresh.timed_out thread={thread_id} turn={turn_id}"
                                );
                            }
                            Err(ClaudeAuthRefreshFailure::Failed(detail)) => {
                                eprintln!(
                                    "claude.auth_refresh.failed thread={thread_id} turn={turn_id} detail={detail}"
                                );
                            }
                        }
                        if cancelled.load(Ordering::SeqCst) {
                            break Err(err(msg));
                        }
                        eprintln!(
                            "claude.auth_refresh.retrying_turn thread={thread_id} turn={turn_id}"
                        );
                        if write_line(
                            &stdin,
                            &user_message(vec![json!({
                                "type": "text",
                                "text": CLAUDE_AUTH_REFRESH_CONTINUATION_PROMPT,
                            })]),
                        )
                        .is_ok()
                        {
                            continue;
                        }
                        turn_error_message = Some(msg.clone());
                    }
                    emit_claude_terminal_failure_activity(
                        &conn,
                        thread_id,
                        &turn_id,
                        &v,
                        assistant_error.as_ref(),
                        cancelled.load(Ordering::SeqCst),
                    );
                    break Err(err(msg));
                }
                // SDK telemetry frames the adapter does not project as
                // transcript content yet. They are known kinds, not drift.
                "tool_progress"
                | "tool_use_summary"
                | "auth_status"
                | "rate_limit_event"
                | "rate_limit_info"
                | "control_request"
                | "control_response" => {}
                _ => {
                    let kind = format!("type:{base_type}");
                    if warned_unhandled_sdk_kinds.insert(kind.clone()) {
                        eprintln!(
                            "claude.sdk.unhandled_kind kind={kind} message=Unhandled Claude SDK message type '{base_type}'."
                        );
                    }
                }
            }
        }
    })();

    if let Ok(mut map) = RUNNING.lock() {
        map.remove(thread_id);
    }
    if let Ok(c) = open_state_rw() {
        let _ = append_assistant_text(&c, thread_id, &assistant_msg_id, &turn_id, "", false);
    }

    let cancelled_flag = cancelled.load(Ordering::SeqCst);
    let clean = matches!(result, Ok(ref reason) if reason == "completed") && !cancelled_flag;
    let turn_end_status = if clean {
        "completed"
    } else if cancelled_flag {
        "stopped"
    } else {
        "failed"
    };
    claude_settle_streaming_tools_at_turn_end(
        &conn,
        &task_state,
        thread_id,
        &turn_id,
        &mut streaming_tools,
        turn_end_status,
    );
    claude_settle_foreground_tasks_at_turn_end(
        &conn,
        thread_id,
        &turn_id,
        &mut task_state,
        &mut terminal_task_ids,
        &known_background_task_ids,
        turn_end_status,
    );
    if settlement_metrics.is_none() {
        let carried = final_result_frame.is_some();
        let carried_leg = final_result_frame
            .as_ref()
            .map(|result| {
                let max_tokens = context_usage_state
                    .effective_budget(&selected_settings, selected_model.as_deref());
                claude_result_leg_usage(
                    result.get("usage").filter(|value| value.is_object()),
                    max_tokens,
                )
            });
        let empty_leg = ClaudeResultLeg {
            snapshot: None,
            processed_tokens: None,
            cache_read_tokens: None,
        };
        let settlement = token_accounting.settle_result_metrics(
            false,
            carried,
            carried,
            carried_leg.as_ref().unwrap_or(&empty_leg),
            0.0,
            retried_cache_read_tokens,
        );
        settlement_metrics = Some((
            settlement.main_loop_tokens,
            settlement.main_loop_cache_read_tokens,
        ));
    }
    let (main_loop_tokens, main_loop_cache_read_tokens) =
        settlement_metrics.unwrap_or((0.0, 0.0));
    let failed_turn = result.is_err() && !cancelled_flag;
    let completion_now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    final_usage = Some(claude_turn_completed_payload(
        &mut token_accounting,
        final_result_frame.as_ref(),
        main_loop_tokens,
        main_loop_cache_read_tokens,
        &ClaudeTurnCompletionDiagnostics {
            assistant_error: assistant_error.as_ref(),
            failed: failed_turn,
            usage_windows: &usage_windows,
            now_ms: completion_now_ms,
        },
    ));
    let outcome: Result<(), WsErr> = (|| -> Result<(), WsErr> {
        let conn = open_state_rw()?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")
            .map_err(|e| err(e.to_string()))?;
        match result {
            Ok(_) => {
                let interrupted = cancelled_flag;
                let state = if interrupted {
                    "interrupted"
                } else {
                    "completed"
                };
                let status = if interrupted { "interrupted" } else { "ready" };
                write_turn_completed_activity(
                    &conn,
                    thread_id,
                    &turn_id,
                    state,
                    "claudeAgent",
                    final_usage.as_ref(),
                    None,
                );
                set_turn_state(&conn, thread_id, &turn_id, state, true)?;
                if state == "completed" {
                    crate::checkpointing::capture_turn_checkpoint(
                        thread_id,
                        &turn_id,
                        std::path::PathBuf::from(&cwd),
                    );
                }
                set_session(
                    &conn,
                    thread_id,
                    status,
                    Some(""),
                    None,
                    session_id.as_deref(),
                )?;
                session_set_event(
                    &conn,
                    thread_id,
                    &json!({"threadId": thread_id, "status": status, "providerName": "claudeAgent", "activeTurnId": null, "runtimeMode": turn_runtime_mode, "lastError": null, "updatedAt": iso_now_ms()}),
                )?;
                crate::orchestration_engine::provider_turn_ended(
                    &conn, thread_id, &turn_id, state,
                );
                Ok(())
            }
            Err(e) => {
                let (state, status) = if cancelled_flag {
                    ("interrupted", "interrupted")
                } else {
                    ("error", "error")
                };
                let reported_error = turn_error_message
                    .clone()
                    .unwrap_or_else(|| format!("{:?}", e));
                let session_error = turn_error_message.clone().unwrap_or_else(|| e.0.clone());
                write_turn_completed_activity(
                    &conn,
                    thread_id,
                    &turn_id,
                    state,
                    "claudeAgent",
                    final_usage.as_ref(),
                    Some(&reported_error),
                );
                set_turn_state(&conn, thread_id, &turn_id, state, true)?;
                // Usage-limit evidence: schedule automatic recovery while the
                // session still carries the active turn (`source` requires it).
                if !cancelled_flag {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    if let Some(reset_at) =
                        crate::usage_limit::usage_limit_reset_at(&usage_windows, now_ms)
                    {
                        let _ = crate::orchestration_engine::dispatch_usage_limit_detection(
                            &conn, thread_id, &turn_id, &reset_at, "claudeAgent",
                        );
                    }
                }
                set_session(
                    &conn,
                    thread_id,
                    status,
                    Some(""),
                    Some(&session_error),
                    session_id.as_deref(),
                )?;
                session_set_event(
                    &conn,
                    thread_id,
                    &json!({"threadId": thread_id, "status": status, "providerName": "claudeAgent", "activeTurnId": null, "runtimeMode": turn_runtime_mode, "lastError": session_error, "updatedAt": iso_now_ms()}),
                )?;
                crate::orchestration_engine::provider_turn_ended(
                    &conn, thread_id, &turn_id, state,
                );
                Err(e)
            }
        }
    })();

    // Upstream retires the live query after publishing a failed turn only for
    // assistant errors that require a fresh process. Edge blocks and non-auth
    // failures keep the reusable session parked for the next message.
    let keep_live_process = claude_turn_keeps_live_process(
        clean,
        cancelled_flag,
        final_result_frame.is_some(),
        assistant_error.as_ref(),
    );
    if keep_live_process {
        if child.try_wait().ok().flatten().is_none() {
            let parked = ParkedClaude {
                child,
                stdin,
                reader,
                session_id: session_id.clone(),
                launch_key,
                lifecycle_generation: session_generation.clone(),
                fast_mode_signature: last_fast_mode_signature.clone(),
                last_result_uuid: last_result_uuid.clone(),
                cache_observation: cache_observation.clone(),
                token_accounting: token_accounting.clone(),
                last_known_token_usage: last_known_token_usage.clone(),
                base_permission_mode: process_base_permission_mode.clone(),
                spawn_permission_mode: process_spawn_permission_mode.clone(),
                first_turn_spawn_mode_authoritative: false,
                last_interaction_mode: Some(effective_interaction_mode.clone()),
                discovery: session_discovery.clone(),
                flag_state: current_flag_state.clone(),
                api_model: current_api_model.clone(),
                context_usage: context_usage_state.clone(),
                known_background_task_ids: known_background_task_ids.clone(),
                terminal_task_ids: terminal_task_ids.clone(),
                task_state: task_state.clone(),
                warned_unhandled_sdk_kinds: warned_unhandled_sdk_kinds.clone(),
            };
            let registered = if let Ok(mut parked_map) = PARKED.lock() {
                parked_map.insert(thread_id.to_string(), parked);
                true
            } else {
                drop_parked(parked);
                false
            };
            if registered {
                crate::parked_lru::register(thread_id, "claude");
            } else if let Ok(c) = open_state_rw() {
                crate::orchestration_engine::provider_session_exited(
                    &c,
                    thread_id,
                    session_generation.as_deref(),
                    &iso_now_ms(),
                );
            }
        } else {
            let _ = child.kill();
            let _ = child.wait();
            if let Ok(c) = open_state_rw() {
                crate::orchestration_engine::provider_session_exited(
                    &c,
                    thread_id,
                    session_generation.as_deref(),
                    &iso_now_ms(),
                );
            }
        }
    } else {
        let _ = child.kill();
        let _ = child.wait();
        if let Ok(c) = open_state_rw() {
            crate::orchestration_engine::provider_session_exited(
                &c,
                thread_id,
                session_generation.as_deref(),
                &iso_now_ms(),
            );
        }
    }
    if outcome.is_ok() || cancelled_flag {
        crate::orchestration_engine::continue_queued_turn(thread_id);
    }
    outcome
}

#[cfg(test)]
mod subagent_tests {
    #[test]
    fn custom_binary_settings_override_test_environment_fallback() {
        let default_settings = serde_json::json!({
            "providers": {"claudeAgent": {"binaryPath": "claude"}}
        });
        let env = |key: &str| (key == "SYNARA_CLAUDE_CLI").then(|| "C:/env-claude".to_string());
        assert_eq!(
            super::claude_binary_from_settings(&default_settings, None, None, env),
            "C:/env-claude"
        );

        let custom_settings = serde_json::json!({
            "providers": {"claudeAgent": {"binaryPath": "C:/configured-claude"}}
        });
        assert_eq!(
            super::claude_binary_from_settings(&custom_settings, None, None, env),
            "C:/configured-claude"
        );
        assert_eq!(
            super::claude_binary_from_settings(
                &custom_settings,
                None,
                Some("C:/turn-claude"),
                env,
            ),
            "C:/turn-claude"
        );
    }

    #[test]
    fn launch_key_includes_process_identity_inputs() {
        let settings = serde_json::Value::Null;
        let key = |home: Option<&str>, artifacts: bool, permission: Option<&str>, thinking: Option<u64>| {
            super::claude_launch_key(
                "claude",
                home,
                "env-a",
                "C:/repo",
                "full-access",
                None,
                &settings,
                Some("claudeAgent"),
                artifacts,
                permission,
                thinking,
            )
        };
        let first = key(Some("C:/homes/a"), false, Some("bypassPermissions"), None);
        assert_ne!(first, key(Some("C:/homes/b"), false, Some("bypassPermissions"), None));
        assert_ne!(first, key(Some("C:/homes/a"), true, Some("bypassPermissions"), None));
        assert_ne!(first, key(Some("C:/homes/a"), false, Some("default"), None));
        assert_ne!(first, key(Some("C:/homes/a"), false, Some("bypassPermissions"), Some(4096)));
        assert_ne!(
            key(Some("C:/homes/a"), false, Some("bypassPermissions"), Some(0)),
            key(Some("C:/homes/a"), false, Some("bypassPermissions"), None)
        );
    }

    #[test]
    fn launch_key_tracks_spawn_fixed_profile_but_not_model_identity() {
        let key_for = |selection: serde_json::Value| {
            let settings = super::spawn_fixed_claude_settings(&super::selected_claude_settings(&selection));
            let effort = super::selected_claude_effort(&selection);
            super::claude_launch_key(
                "claude",
                None,
                "env-a",
                "C:/repo",
                "full-access",
                effort.as_deref().filter(|effort| *effort == "max"),
                &settings,
                Some("claudeAgent"),
                false,
                None,
                None,
            )
        };
        let opus_four = serde_json::json!({"model":"claude-opus-4-8","options":{"effort":"high"}});
        let opus_five = serde_json::json!({"model":"claude-opus-5","options":{"effort":"high"}});
        assert_eq!(key_for(opus_four.clone()), key_for(opus_five));

        let windowed = serde_json::json!({"model":"claude-opus-4-8","options":{"effort":"high","autoCompactWindow":"1m"}});
        assert_ne!(key_for(opus_four.clone()), key_for(windowed));
        let max_effort = serde_json::json!({"model":"claude-opus-4-8","options":{"effort":"max"}});
        assert_ne!(key_for(opus_four), key_for(max_effort));
    }

    #[test]
    fn claude_catalog_merges_live_effort_labels_for_unknown_model() {
        let catalog = super::claude_catalog_from_initialize(&serde_json::json!({
            "models": [{
                "value": "runtime-fixture-model",
                "displayName": "Runtime fixture",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "xhigh", "max"],
                "supportsAdaptiveThinking": true,
                "supportsFastMode": false,
            }]
        }));
        let model = &catalog["models"][0];
        assert_eq!(
            model["supportedReasoningEfforts"],
            serde_json::json!([
                {"value": "low", "label": "Low"},
                {"value": "xhigh", "label": "Extra High"},
                {"value": "max", "label": "Max"}
            ])
        );
        assert_eq!(model["supportsThinkingToggle"], serde_json::json!(false));
        assert_eq!(model["supportsFastMode"], serde_json::json!(false));
        assert!(model.get("defaultReasoningEffort").is_none());
        let descriptors = model["optionDescriptors"].as_array().expect("option descriptors");
        assert_eq!(descriptors.len(), 1);
        let effort = &descriptors[0];
        assert_eq!(effort["id"], serde_json::json!("effort"));
        assert_eq!(effort["label"], serde_json::json!("Reasoning"));
        assert_eq!(effort["type"], serde_json::json!("select"));
        assert!(effort.get("currentValue").is_none());
        assert_eq!(
            effort["options"],
            serde_json::json!([
                {"id": "low", "label": "Low"},
                {"id": "xhigh", "label": "Extra High"},
                {"id": "max", "label": "Max"}
            ])
        );
    }

    #[test]
    fn claude_catalog_keeps_static_default_and_modes_on_native_cli_ladder() {
        let catalog = super::claude_catalog_from_initialize(&serde_json::json!({
            "models": [{
                "value": "claude-fable-5-1",
                "displayName": "Claude Fable 5.1",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                "supportsAdaptiveThinking": true,
                "supportsFastMode": false,
            }]
        }));
        let model = &catalog["models"][0];
        assert_eq!(
            model["supportedReasoningEfforts"],
            serde_json::json!([
                {"value": "low", "label": "Low"},
                {"value": "medium", "label": "Medium"},
                {"value": "high", "label": "High"},
                {"value": "xhigh", "label": "Extra High"},
                {"value": "max", "label": "Max"},
                {"value": "ultracode", "label": "Ultracode"}
            ])
        );
        let descriptors = model["optionDescriptors"].as_array().expect("option descriptors");
        let effort = descriptors
            .iter()
            .find(|descriptor| descriptor["id"] == serde_json::json!("effort"))
            .expect("effort descriptor");
        assert_eq!(effort["currentValue"], serde_json::json!("high"));
        let default_options = effort["options"]
            .as_array()
            .expect("effort options")
            .iter()
            .filter(|option| option.get("isDefault") == Some(&serde_json::json!(true)))
            .filter_map(|option| option["id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(default_options, vec!["high"]);
        let ultracode = effort["options"]
            .as_array()
            .expect("effort options")
            .iter()
            .find(|option| option["id"] == serde_json::json!("ultracode"))
            .expect("ultracode option");
        assert_eq!(ultracode["description"], serde_json::json!("xhigh + workflows"));
        let auto_compact = descriptors
            .iter()
            .find(|descriptor| descriptor["id"] == serde_json::json!("autoCompactWindow"))
            .expect("auto compact descriptor");
        assert_eq!(auto_compact["currentValue"], serde_json::json!("auto"));
    }

    #[test]
    fn claude_catalog_matches_upstream_descriptor_shape_without_effort_metadata() {
        let catalog = super::claude_catalog_from_initialize(&serde_json::json!({
            "models": [{
                "value": "claude-fable-5[1m]",
                "resolvedModel": "claude-fable-5[1m]",
                "displayName": "Fable",
                "description": "Claude Fable 5",
                "supportsAutoMode": true,
            }]
        }));
        let model = &catalog["models"][0];
        let mut top_level = model.as_object().expect("model object").clone();
        top_level.remove("optionDescriptors");
        assert_eq!(
            serde_json::Value::Object(top_level),
            serde_json::json!({
                "slug": "claude-fable-5[1m]",
                "resolvedModel": "claude-fable-5[1m]",
                "name": "Fable",
                "supportsAutoMode": true,
            })
        );
        let descriptors = model["optionDescriptors"].as_array().expect("option descriptors");
        let ids = descriptors
            .iter()
            .filter_map(|descriptor| descriptor["id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["effort", "autoCompactWindow"]);
        let auto_compact = descriptors
            .iter()
            .find(|descriptor| descriptor["id"] == serde_json::json!("autoCompactWindow"))
            .expect("auto compact descriptor");
        assert_eq!(
            auto_compact,
            &serde_json::json!({
                "id": "autoCompactWindow",
                "label": "Auto-compact",
                "type": "select",
                "currentValue": "auto",
                "options": [
                    {"id": "auto", "label": "Auto (Claude Code)", "isDefault": true},
                    {"id": "200k", "label": "200k"},
                    {"id": "400k", "label": "400k"},
                    {"id": "1m", "label": "1M"}
                ]
            })
        );
    }

    #[test]
    fn claude_catalog_honors_supports_effort_false_and_thinking_base_capability() {
        let catalog = super::claude_catalog_from_initialize(&serde_json::json!({
            "models": [
                {
                    "value": "claude-opus-4-8",
                    "displayName": "Claude Opus 4.8",
                    "supportsEffort": false,
                    "supportsAdaptiveThinking": false,
                    "supportsFastMode": true,
                },
                {
                    "value": "claude-haiku-4-5",
                    "displayName": "Claude Haiku 4.5",
                    "supportsEffort": false,
                    "supportsFastMode": false,
                }
            ]
        }));
        let opus = &catalog["models"][0];
        assert_eq!(opus["supportedReasoningEfforts"], serde_json::json!([]));
        let opus_descriptors = opus["optionDescriptors"].as_array().expect("opus descriptors");
        assert!(opus_descriptors
            .iter()
            .all(|descriptor| descriptor["id"] != serde_json::json!("effort")));
        assert!(opus_descriptors
            .iter()
            .any(|descriptor| descriptor["id"] == serde_json::json!("fastMode")));
        assert!(opus_descriptors
            .iter()
            .any(|descriptor| descriptor["id"] == serde_json::json!("autoCompactWindow")));

        let haiku = &catalog["models"][1];
        let haiku_descriptors = haiku["optionDescriptors"].as_array().expect("haiku descriptors");
        let thinking = haiku_descriptors
            .iter()
            .find(|descriptor| descriptor["id"] == serde_json::json!("thinking"))
            .expect("thinking descriptor");
        assert_eq!(
            thinking,
            &serde_json::json!({
                "id": "thinking",
                "label": "Thinking",
                "type": "boolean",
                "currentValue": true
            })
        );
    }

    #[test]
    fn claude_catalog_resolves_aliases_and_newer_family_fallbacks() {
        let catalog = super::claude_catalog_from_initialize(&serde_json::json!({
            "models": [
                {"value": "opus", "displayName": "Opus"},
                {"value": "claude-opus-6", "displayName": "Future Opus"},
                {"value": "claude-opus-4.8[1m]", "displayName": "Opus 4.8"}
            ]
        }));
        let default_effort = |index: usize| -> String {
            let descriptors = catalog["models"][index]["optionDescriptors"]
                .as_array()
                .expect("descriptors");
            let effort = descriptors
                .iter()
                .find(|descriptor| descriptor["id"] == serde_json::json!("effort"))
                .expect("effort descriptor");
            effort["currentValue"].as_str().unwrap_or("").to_string()
        };
        assert_eq!(default_effort(0), "high");
        assert_eq!(default_effort(1), "high");
        assert_eq!(default_effort(2), "high");
    }

    #[test]
    fn claude_artifacts_setting_defaults_off_and_reads_server_value() {
        assert!(!super::claude_enable_artifacts_from_settings(&serde_json::json!({})));
        assert!(super::claude_enable_artifacts_from_settings(&serde_json::json!({
            "providers": {"claudeAgent": {"enableArtifacts": true}}
        })));
    }

    #[test]
    fn session_discovery_uses_initialize_commands_and_account_keys() {
        let plan = super::ClaudeAccountPlan {
            environment: Vec::new(),
            home_path: Some("C:/homes/a".to_string()),
            home_overrides: Vec::new(),
            home_is_isolated: true,
            account_boundary: true,
            environment_fingerprint: "env-a".to_string(),
        };
        let init = serde_json::json!({
            "commands": [
                {"name": " compact ", "description": "Compact"},
                {"name": "slides"},
                {"name": ""}
            ],
            "tools": ["Artifact", "Bash"],
            "agents": [
                {"name":" build ","description":"Build agent","model":"claude-opus-4-8"},
                {"name":""}
            ]
        });
        let discovery = super::new_session_discovery(
            &init,
            Some("claudeAgent"),
            "claude",
            &plan,
            "C:/repo",
            true,
        );
        {
            let snapshot = discovery.lock().unwrap();
            assert_eq!(
                snapshot
                    .commands
                    .iter()
                    .filter_map(|row| row.get("name").and_then(serde_json::Value::as_str))
                    .collect::<Vec<_>>(),
                vec!["compact", "slides"]
            );
            assert_eq!(
                snapshot.init_tool_names,
                Some(vec!["Artifact".to_string(), "Bash".to_string()])
            );
            assert_eq!(
                snapshot.agents,
                Some(vec![serde_json::json!({
                    "name":" build ",
                    "displayName":" build ",
                    "description":"Build agent",
                    "model":"claude-opus-4-8"
                }), serde_json::json!({"name":"","displayName":""})])
            );
            assert_eq!(
                snapshot.command_discovery_key,
                super::claude_discovery_key(
                    None,
                    "claude",
                    Some("C:/homes/a"),
                    "env-a",
                    Some("C:/repo"),
                )
            );
        }
        let account_key = super::claude_discovery_key(
            Some("claudeAgent"),
            "claude",
            Some("C:/homes/a"),
            "env-a",
            None,
        );
        let command_key = super::claude_discovery_key(
            Some("claudeAgent"),
            "claude",
            Some("C:/homes/a"),
            "env-a",
            Some("C:/repo"),
        );
        assert_eq!(
            super::discovery_agents(&discovery, &account_key),
            Some(vec![serde_json::json!({"name":" build ","displayName":" build ","description":"Build agent","model":"claude-opus-4-8"}), serde_json::json!({"name":"","displayName":""})])
        );
        super::prime_session_agents_cache(&discovery);
        let cached = super::cached_claude_agents(&account_key).expect("primed agent cache");
        assert_eq!(cached.get("source").and_then(serde_json::Value::as_str), Some("sdk"));
        assert_eq!(cached.get("cached").and_then(serde_json::Value::as_bool), Some(true));
        assert!(super::discovery_agents(&discovery, &command_key).is_none());
        assert!(super::discovery_matches(&discovery, &account_key, true, true).is_some());
        assert!(super::discovery_matches(&discovery, &account_key, false, true).is_some());
        assert!(super::discovery_matches(&discovery, &command_key, true, false).is_some());
        assert!(super::discovery_matches(&discovery, &command_key, false, false).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_environment_overlay_is_case_insensitive_and_last_wins() {
        let normalized = super::normalize_environment_entries(&[
            ("Home".to_string(), "first".to_string()),
            ("HOME".to_string(), "second".to_string()),
            ("Marker".to_string(), "yes".to_string()),
        ]);
        assert_eq!(
            normalized,
            vec![
                ("HOME".to_string(), "second".to_string()),
                ("MARKER".to_string(), "yes".to_string()),
            ]
        );
    }

    #[test]
    fn environment_fingerprint_tracks_overlay_changes() {
        let first = super::environment_fingerprint(&[("A".to_string(), "1".to_string())]);
        let second = super::environment_fingerprint(&[("A".to_string(), "2".to_string())]);
        assert_ne!(first, second);
    }

    #[test]
    fn claude_environment_record_validation_matches_contract_shape() {
        assert_eq!(
            super::parse_claude_environment(&serde_json::json!({
                "AWS_PROFILE": "work",
                "_CLAUDE_TEST": "yes",
            })),
            Some(vec![
                ("AWS_PROFILE".to_string(), "work".to_string()),
                ("_CLAUDE_TEST".to_string(), "yes".to_string()),
            ])
        );
        assert_eq!(
            super::parse_claude_environment(&serde_json::json!({})),
            Some(Vec::new())
        );
        for invalid in [
            serde_json::json!({"1BAD": "x"}),
            serde_json::json!({"GOOD": 1}),
            serde_json::json!([]),
        ] {
            assert_eq!(super::parse_claude_environment(&invalid), None);
        }
    }

    #[test]
    fn explicit_claude_environment_replaces_instance_overlay_and_isolates_home() {
        let plan = super::claude_account_plan_with_environment(
            Some("claudeAgent"),
            None,
            Some(vec![
                ("Aws_Profile".to_string(), "turn-aws".to_string()),
                ("VERTEX_REGION_CLAUDE_TEST".to_string(), "turn-vertex".to_string()),
            ]),
        );
        assert!(plan.account_boundary);
        let assert_isolated = |plan: &super::ClaudeAccountPlan| {
            if cfg!(target_os = "macos") {
                let isolated = crate::claude_environment::isolated_home_path(
                    &crate::todo::state_dir(),
                    Some("claudeAgent"),
                );
                let config = std::path::Path::new(&isolated).join(".claude");
                assert!(plan.home_path.is_none());
                for key in ["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"] {
                    assert_eq!(super::environment_value(&plan.environment, key), config.to_str());
                }
            } else {
                assert!(plan.home_path.is_some() && plan.home_is_isolated);
            }
        };
        assert_isolated(&plan);
        let aws_key = if cfg!(windows) { "AWS_PROFILE" } else { "Aws_Profile" };
        assert_eq!(
            super::environment_value(&plan.environment, aws_key),
            Some("turn-aws")
        );
        assert_eq!(
            super::environment_value(&plan.environment, "VERTEX_REGION_CLAUDE_TEST"),
            Some("turn-vertex")
        );

        let empty = super::claude_account_plan_with_environment(
            Some("claudeAgent"),
            None,
            Some(Vec::new()),
        );
        assert!(empty.account_boundary);
        assert_isolated(&empty);
        let absent = super::claude_account_plan_with_environment(Some("claudeAgent"), None, None);
        assert_ne!(
            empty.environment_fingerprint, absent.environment_fingerprint,
            "explicit empty isolation must not share the ambient-environment identity"
        );
    }

    #[test]
    fn permission_mode_tracks_plan_and_runtime_base() {
        assert_eq!(
            super::desired_permission_mode("plan", Some("bypassPermissions"), None),
            Some("plan")
        );
        assert_eq!(
            super::desired_permission_mode("default", Some("bypassPermissions"), Some("plan")),
            Some("bypassPermissions")
        );
        assert_eq!(
            super::desired_permission_mode("default", Some("default"), None),
            Some("default")
        );
        assert_eq!(super::desired_permission_mode("default", None, None), None);
        assert_eq!(
            super::desired_permission_mode("default", None, Some("plan")),
            Some("default")
        );
    }

    #[test]
    fn provider_permission_mode_overrides_runtime_except_auto() {
        assert_eq!(
            super::configured_permission_mode("approval-required", Some("acceptEdits")),
            Some("acceptEdits")
        );
        assert_eq!(
            super::configured_permission_mode("full-access", Some("plan")),
            Some("plan")
        );
        assert_eq!(
            super::configured_permission_mode("auto", Some("plan")),
            Some("auto")
        );
        assert_eq!(
            super::configured_permission_mode("approval-required", Some("invalid")),
            Some("default")
        );
        assert_eq!(super::configured_permission_mode("unknown", Some("invalid")), None);
    }

    #[test]
    fn permission_spawn_args_match_the_sdk_cli_contract() {
        assert_eq!(
            super::permission_spawn_args(Some("bypassPermissions")),
            vec![
                "--permission-mode".to_string(),
                "bypassPermissions".to_string(),
                "--allow-dangerously-skip-permissions".to_string(),
            ]
        );
        assert_eq!(
            super::permission_spawn_args(Some("acceptEdits")),
            vec![
                "--permission-mode".to_string(),
                "acceptEdits".to_string(),
            ]
        );
        assert!(super::permission_spawn_args(None).is_empty());
    }

    #[test]
    fn max_thinking_spawn_args_follow_the_sdk_budget_contract() {
        assert_eq!(
            super::max_thinking_spawn_args(Some(4096)),
            vec![
                "--max-thinking-tokens".to_string(),
                "4096".to_string(),
            ]
        );
        assert_eq!(
            super::max_thinking_spawn_args(Some(0)),
            vec!["--thinking=disabled".to_string()]
        );
        assert!(super::max_thinking_spawn_args(None).is_empty());
    }

    #[test]
    fn payload_max_thinking_tokens_requires_a_nonnegative_integer() {
        let payload = serde_json::json!({
            "providerOptions": {"claudeAgent": {"maxThinkingTokens": 2048}}
        });
        assert_eq!(
            super::payload_claude_max_thinking_tokens(Some(&payload)),
            Some(2048)
        );
        for value in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("2048"),
        ] {
            let invalid = serde_json::json!({
                "providerOptions": {"claudeAgent": {"maxThinkingTokens": value}}
            });
            assert_eq!(
                super::payload_claude_max_thinking_tokens(Some(&invalid)),
                None
            );
        }
    }

    #[test]
    fn payload_enable_artifacts_requires_a_boolean() {
        let payload = serde_json::json!({
            "providerOptions": {"claudeAgent": {"enableArtifacts": true}}
        });
        assert_eq!(
            super::payload_claude_enable_artifacts(Some(&payload)),
            Some(true)
        );
        let invalid = serde_json::json!({
            "providerOptions": {"claudeAgent": {"enableArtifacts": "true"}}
        });
        assert_eq!(
            super::payload_claude_enable_artifacts(Some(&invalid)),
            None
        );
    }

    #[test]
    fn payload_permission_mode_reads_claude_provider_options() {
        let payload = serde_json::json!({
            "providerOptions": {"claudeAgent": {"permissionMode": "dontAsk"}}
        });
        assert_eq!(
            super::payload_claude_permission_mode(Some(&payload)),
            Some("dontAsk")
        );
        let invalid = serde_json::json!({
            "providerOptions": {"claudeAgent": {"permissionMode": "sometimes"}}
        });
        assert_eq!(super::payload_claude_permission_mode(Some(&invalid)), None);
    }

    #[test]
    fn compaction_command_detection_matches_native_slash_command() {
        assert!(super::is_claude_compaction_command("/compact"));
        assert!(super::is_claude_compaction_command("  /compact concise"));
        assert!(!super::is_claude_compaction_command("/compaction"));
    }

    #[test]
    fn claude_extended_context_windows_use_1m_api_model_suffix() {
        for window in ["400k", "1m"] {
            let selection = serde_json::json!({
                "model":"claude-opus-4-6",
                "options":{"autoCompactWindow":window}
            });
            assert_eq!(
                super::selected_claude_model(&selection).as_deref(),
                Some("claude-opus-4-6[1m]")
            );
        }
        let suffixed = serde_json::json!({
            "model":"claude-opus-4-6[1m]",
            "options":{"autoCompactWindow":"1m"}
        });
        assert_eq!(
            super::selected_claude_model(&suffixed).as_deref(),
            Some("claude-opus-4-6[1m]")
        );
        let standard = serde_json::json!({
            "model":"claude-opus-4-6",
            "options":{"autoCompactWindow":"200k"}
        });
        assert_eq!(
            super::selected_claude_model(&standard).as_deref(),
            Some("claude-opus-4-6")
        );
    }

    #[test]
    fn compaction_usage_state_skips_only_the_compaction_message() {
        let mut state = "current";
        let mut compaction_id = None;
        assert!(super::claude_usage_is_current_after_compaction(
            &mut state,
            &mut compaction_id,
            &Some("msg_before".to_string()),
        ));
        state = "skip-compaction-call";
        assert!(!super::claude_usage_is_current_after_compaction(
            &mut state,
            &mut compaction_id,
            &Some("msg_compact".to_string()),
        ));
        assert_eq!(state, "awaiting-fresh-assistant");
        assert_eq!(compaction_id.as_deref(), Some("msg_compact"));
        assert!(!super::claude_usage_is_current_after_compaction(
            &mut state,
            &mut compaction_id,
            &Some("msg_compact".to_string()),
        ));
        assert!(super::claude_usage_is_current_after_compaction(
            &mut state,
            &mut compaction_id,
            &Some("msg_fresh".to_string()),
        ));
        assert_eq!(state, "current");
    }

    #[test]
    fn context_window_usage_normalization_matches_upstream_shape() {
        let usage = serde_json::json!({
            "input_tokens": 1000,
            "cache_creation_input_tokens": 2000,
            "cache_read_input_tokens": 3000,
            "output_tokens": 1000,
            "total_tokens": 1_200_000,
            "tool_uses": 2,
            "duration_ms": 1200,
        });
        let normalized = super::normalize_claude_context_usage(Some(&usage), 1_000_000.0)
            .expect("usage snapshot");
        assert_eq!(normalized["usedTokens"], serde_json::json!(1_000_000));
        assert_eq!(normalized["lastUsedTokens"], serde_json::json!(1_000_000));
        assert_eq!(normalized["totalProcessedTokens"], serde_json::json!(1_200_000));
        assert_eq!(normalized["inputTokens"], serde_json::json!(6_000));
        assert_eq!(normalized["outputTokens"], serde_json::json!(1_000));
        assert_eq!(normalized["maxTokens"], serde_json::json!(1_000_000));
        assert_eq!(normalized["toolUses"], serde_json::json!(2));
        assert_eq!(normalized["durationMs"], serde_json::json!(1_200));
        assert!(super::normalize_claude_context_usage(
            Some(&serde_json::json!({"input_tokens":0,"output_tokens":0})),
            200_000.0,
        )
        .is_none());
    }

    #[test]
    fn context_window_budget_uses_model_usage_and_selected_auto_window() {
        let model_usage = serde_json::json!({
            "claude-opus-5": {"contextWindow": 1_000_000}
        });
        assert_eq!(
            super::effective_claude_context_budget(
                Some(&model_usage),
                &serde_json::json!({}),
                Some("claude-opus-5"),
            ),
            1_000_000.0,
        );
        assert_eq!(
            super::effective_claude_context_budget(
                Some(&model_usage),
                &serde_json::json!({"autoCompactWindow":400_000}),
                Some("claude-opus-5[1m]"),
            ),
            400_000.0,
        );
        assert_eq!(
            super::effective_claude_context_budget(
                None,
                &serde_json::json!({"autoCompactWindow":1_000_000}),
                Some("claude-opus-5[1m]"),
            ),
            1_000_000.0,
        );
        let stale_report = serde_json::json!({
            "claude-opus-5": {"contextWindow": 200_000}
        });
        assert_eq!(
            super::effective_claude_context_budget(
                Some(&stale_report),
                &serde_json::json!({"autoCompactWindow":1_000_000}),
                Some("claude-opus-5[1m]"),
            ),
            1_000_000.0,
        );
        assert_eq!(
            super::effective_claude_context_budget(
                None,
                &serde_json::json!({}),
                Some("claude-opus-5"),
            ),
            1_000_000.0,
        );
        assert_eq!(
            super::context_window_configured_payload(
                &serde_json::json!({"autoCompactWindow":400_000}),
            ),
            serde_json::json!({"maxTokens":400_000}),
        );
        assert_eq!(
            super::context_window_configured_payload(&serde_json::json!({})),
            serde_json::json!({"cleared":true}),
        );
    }

    #[test]
    fn cold_discovery_singleflight_shares_same_key_and_serializes_distinct_keys() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let starts = std::sync::Arc::new(AtomicUsize::new(0));
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(AtomicUsize::new(0));
        let barrier = std::sync::Arc::new(Barrier::new(3));
        let suffix = super::uuid_v4();
        let run = |key: String| {
            let starts = starts.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                super::shared_json_discovery_result(&key, || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(serde_json::json!({"ok": true}))
                })
                .expect("discovery succeeds")
            })
        };
        let same_a = run(format!("same-{suffix}"));
        let same_b = run(format!("same-{suffix}"));
        let distinct = run(format!("distinct-{suffix}"));
        for thread in [same_a, same_b, distinct] {
            thread.join().expect("discovery thread");
        }
        assert_eq!(starts.load(Ordering::SeqCst), 2, "same key joins; distinct key runs once");
        assert_eq!(max_active.load(Ordering::SeqCst), 1, "temporary discovery processes serialize");
    }

    #[test]
    fn model_discovery_singleflight_does_not_serialize_distinct_keys() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Barrier;

        let starts = std::sync::Arc::new(AtomicUsize::new(0));
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(AtomicUsize::new(0));
        let barrier = std::sync::Arc::new(Barrier::new(3));
        let suffix = super::uuid_v4();
        let run = |key: String| {
            let starts = starts.clone();
            let active = active.clone();
            let max_active = max_active.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                super::shared_json_discovery_result_with_policy(&key, false, || {
                    starts.fetch_add(1, Ordering::SeqCst);
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(serde_json::json!({"ok": true}))
                })
                .expect("model discovery succeeds")
            })
        };
        let same_a = run(format!("model-same-{suffix}"));
        let same_b = run(format!("model-same-{suffix}"));
        let distinct = run(format!("model-distinct-{suffix}"));
        for thread in [same_a, same_b, distinct] {
            thread.join().expect("model discovery thread");
        }
        assert_eq!(starts.load(Ordering::SeqCst), 2, "same model key joins; distinct key runs once");
        assert_eq!(max_active.load(Ordering::SeqCst), 2, "distinct model discoveries are not serialized");
    }

    #[test]
    fn cold_discovery_serial_tail_is_fifo() {
        let suffix = super::uuid_v4();
        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let started = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let first = {
            let order = order.clone();
            let started = started.clone();
            let key = format!("fifo-first-{suffix}");
            std::thread::spawn(move || {
                super::shared_json_discovery_result(&key, || {
                    let (lock, condvar) = &*started;
                    *lock.lock().expect("started lock") = true;
                    condvar.notify_all();
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    order.lock().expect("order lock").push("first".to_string());
                    Ok(serde_json::json!({"ok": true}))
                })
                .expect("first discovery")
            })
        };
        let (lock, condvar) = &*started;
        let mut is_started = lock.lock().expect("started lock");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !*is_started {
            let (next, timeout) = condvar
                .wait_timeout(is_started, std::time::Duration::from_millis(10))
                .expect("started wait");
            is_started = next;
            assert!(!timeout.timed_out() || std::time::Instant::now() < deadline, "first discovery starts");
        }
        drop(is_started);
        let ticket_after_first = super::CLAUDE_DISCOVERY_SERIAL
            .0
            .lock()
            .expect("serial lock")
            .next_ticket;
        let wait_ticket = |ticket: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let current = super::CLAUDE_DISCOVERY_SERIAL
                    .0
                    .lock()
                    .expect("serial lock")
                    .next_ticket;
                if current >= ticket {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "discovery ticket is taken");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        let run_distinct = |label: &'static str| {
            let order = order.clone();
            let key = format!("fifo-{label}-{suffix}");
            std::thread::spawn(move || {
                super::shared_json_discovery_result(&key, || {
                    order.lock().expect("order lock").push(label.to_string());
                    Ok(serde_json::json!({"ok": true}))
                })
                .expect("distinct discovery")
            })
        };
        let second = run_distinct("second");
        wait_ticket(ticket_after_first + 1);
        let third = run_distinct("third");
        wait_ticket(ticket_after_first + 2);
        for thread in [first, second, third] {
            thread.join().expect("discovery thread");
        }
        assert_eq!(
            order.lock().expect("order lock").as_slice(),
            ["first".to_string(), "second".to_string(), "third".to_string()]
        );
    }

    #[test]
    fn claude_cache_model_switch_downgrades_cross_model_evidence() {
        let previous = serde_json::json!({
            "model": "claude-opus-4-8",
            "state": "likely-warm",
            "source": "request-usage",
            "estimatedCacheWriteUsd": 0.02,
            "ttlSeconds": 300.0
        });
        let changed = super::claude_cache_for_model(Some(previous.clone()), Some("claude-opus-5"))
            .expect("cross-model evidence stays present");
        assert_eq!(changed.get("state").and_then(serde_json::Value::as_str), Some("likely-expired"));
        assert_eq!(changed.get("source").and_then(serde_json::Value::as_str), Some("local-estimate"));
        assert!(changed.get("estimatedCacheWriteUsd").is_none());
        assert_eq!(changed.get("ttlSeconds").and_then(serde_json::Value::as_f64), Some(300.0));
        assert_eq!(
            super::claude_cache_for_model(Some(previous), Some("claude-opus-4-8"))
                .and_then(|value| value.get("state").cloned()),
            Some(serde_json::json!("likely-warm"))
        );
    }

    #[test]
    fn claude_cache_observation_derives_request_lifetime_and_context() {
        let usage = serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 3000,
            "cache_creation_input_tokens": 2000,
            "output_tokens": 1000,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 500,
                "ephemeral_1h_input_tokens": 1500
            }
        });
        let observation = super::claude_cache_observation(
            Some("claude-opus-5"),
            Some("claude-root-1"),
            Some("process-1"),
            Some("msg_1"),
            Some(&usage),
            Some("2026-12-14T06:00:00.000Z"),
            None,
        )
        .expect("cache observation");
        assert_eq!(observation["nativeSessionId"], serde_json::json!("claude-root-1"));
        assert_eq!(observation["processId"], serde_json::json!("process-1"));
        assert_eq!(observation["state"], serde_json::json!("likely-warm"));
        assert_eq!(observation["source"], serde_json::json!("request-usage"));
        assert_eq!(observation["contextTokens"], serde_json::json!(7000));
        assert_eq!(observation["ttlSeconds"], serde_json::json!(3600));
        assert_eq!(observation["partialTtlSeconds"], serde_json::json!(300));
        assert_eq!(
            observation["cacheReferenceAt"],
            serde_json::json!("2026-12-14T06:00:00.000Z")
        );
        assert_eq!(observation["lastResponseAt"], observation["observedAt"]);
        assert_eq!(observation["lastRequest"]["messageId"], serde_json::json!("msg_1"));
        assert_eq!(observation["lastRequest"]["inputTokens"], serde_json::json!(1000));
        assert_eq!(
            observation["lastRequest"]["cacheReadInputTokens"],
            serde_json::json!(3000)
        );
        assert_eq!(
            observation["lastRequest"]["cacheCreationInputTokens"],
            serde_json::json!(2000)
        );
    }

    #[test]
    fn claude_cache_observation_retains_lifetime_only_for_same_request_identity() {
        let first_usage = serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 100,
            "cache_creation_input_tokens": 500,
            "output_tokens": 100,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 100,
                "ephemeral_1h_input_tokens": 400
            }
        });
        let first = super::claude_cache_observation(
            Some("claude-opus-5"),
            Some("claude-root-1"),
            Some("process-1"),
            Some("msg_1"),
            Some(&first_usage),
            Some("2026-12-14T06:00:00.000Z"),
            None,
        )
        .expect("first observation");
        let repeated_usage = serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 600,
            "cache_creation_input_tokens": 0,
            "output_tokens": 200
        });
        let repeated = super::claude_cache_observation(
            Some("claude-opus-5"),
            Some("claude-root-1"),
            Some("process-1"),
            Some("msg_1"),
            Some(&repeated_usage),
            None,
            Some(&first),
        )
        .expect("repeated observation");
        assert_eq!(
            repeated["cacheReferenceAt"],
            serde_json::json!("2026-12-14T06:00:00.000Z")
        );
        assert_eq!(repeated["ttlSeconds"], serde_json::json!(3600));
        assert_eq!(repeated["partialTtlSeconds"], serde_json::json!(300));

        let model_changed = super::claude_cache_observation(
            Some("claude-sonnet-5"),
            Some("claude-root-1"),
            Some("process-1"),
            Some("msg_1"),
            Some(&repeated_usage),
            None,
            Some(&first),
        )
        .expect("model-changed observation");
        assert!(model_changed.get("ttlSeconds").is_none());
        assert!(model_changed.get("partialTtlSeconds").is_none());
        assert_ne!(
            model_changed["cacheReferenceAt"],
            serde_json::json!("2026-12-14T06:00:00.000Z")
        );
    }

    #[test]
    fn claude_cache_observation_without_cached_tokens_is_unknown() {
        let usage = serde_json::json!({
            "input_tokens": 1000,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "output_tokens": 100,
            "cache_creation": {"ephemeral_5m_input_tokens": 100}
        });
        let observation = super::claude_cache_observation(
            Some("claude-opus-5"),
            Some("claude-root-1"),
            Some("process-1"),
            Some("msg_1"),
            Some(&usage),
            None,
            None,
        )
        .expect("cache observation");
        assert_eq!(observation["state"], serde_json::json!("unknown"));
        assert!(observation.get("ttlSeconds").is_none());
        assert_eq!(observation["contextTokens"], serde_json::json!(1100));
    }

    /// End-to-end verification of claude subagent mirroring: a fake `claude`
    /// CLI speaks just enough of the stream-json control protocol to emit a
    /// Task tool_use plus task_progress/notification events; the runner must
    /// mirror the subagent into a native child thread titled from the task
    /// description and route the progress text there.
    #[test]
    fn mirrors_task_subagent_into_native_child_thread() {
        if std::process::Command::new("python3")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            eprintln!("skipping: python3 unavailable");
            return;
        }
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let unique = format!(
            "synara-claude-subagent-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        );
        let home = std::env::temp_dir().join(&unique);
        std::fs::create_dir_all(home.join("userdata")).unwrap();
        let fake = home.join("fake-claude.py");
        std::fs::write(
            &fake,
            r#"#!/usr/bin/env python3
import json, sys

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    if msg.get("type") == "control_request":
        emit({
            "type": "control_response",
            "response": {
                "request_id": msg.get("request_id"),
                "subtype": "success",
                "response": {"commands": [], "models": []},
            },
        })
        continue
    if msg.get("type") == "user":
        emit({"type": "system", "subtype": "init", "session_id": "claude-root-1"})
        emit({
            "type": "assistant",
            "message": {"id": "msg_1", "model": "claude-opus-5",
                "usage": {"input_tokens": 1000, "cache_creation_input_tokens": 2000,
                          "cache_read_input_tokens": 3000, "output_tokens": 1000},
                "content": [
                {"type": "text", "text": "Let me delegate that. "},
                {"type": "tool_use", "id": "toolu_1", "name": "Task",
                 "input": {"description": "Research the auth flow", "subagent_type": "explore", "prompt": "go"}},
            ]},
        })
        emit({"type": "system", "subtype": "task_progress", "tool_use_id": "toolu_1",
              "task_id": "task-1", "summary": "Reading the login module"})
        emit({"type": "system", "subtype": "task_progress", "tool_use_id": "toolu_1",
              "task_id": "task-1", "summary": "Checking token storage"})
        emit({"type": "system", "subtype": "task_notification", "tool_use_id": "toolu_1",
              "task_id": "task-1", "status": "completed", "summary": "Auth flow mapped"})
        emit({"type": "assistant", "message": {"content": [
            {"type": "text", "text": "The subagent finished."}]}})
        emit({"type": "result", "subtype": "success", "session_id": "claude-root-1",
              "usage": {"input_tokens": 1000, "cache_creation_input_tokens": 2000,
                        "cache_read_input_tokens": 3000, "output_tokens": 1000,
                        "total_tokens": 1200000, "tool_uses": 2, "duration_ms": 1200},
              "modelUsage": {"claude-opus-5": {"contextWindow": 1000000}}})
"#,
        )
        .unwrap();
        let wrapper = home.join("claude");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", fake.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let previous = ["SYNARA_HOME", "SYNARA_CLAUDE_CLI"].map(|key| (key, std::env::var_os(key)));
        unsafe {
            std::env::set_var("SYNARA_HOME", &home);
            std::env::set_var("SYNARA_CLAUDE_CLI", &wrapper);
        }

        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        crate::migrations::run_pending(&conn).unwrap();
        conn.execute(
            "INSERT INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES ('proj-c', 'project', 'Test Project', '/tmp', '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        drop(conn);

        let mut cmd = serde_json::Map::new();
        cmd.insert("type".into(), serde_json::json!("thread.create"));
        cmd.insert(
            "commandId".into(),
            serde_json::json!(crate::orchestration_engine::uuid_v4()),
        );
        cmd.insert("threadId".into(), serde_json::json!("claude-parent-1"));
        cmd.insert("projectId".into(), serde_json::json!("proj-c"));
        cmd.insert("title".into(), serde_json::json!("Claude parent"));
        cmd.insert(
            "createdAt".into(),
            serde_json::json!("2026-01-01T00:00:01.000Z"),
        );
        crate::orchestration_engine::thread_create(&cmd).unwrap();

        super::start_turn(
            "claude-parent-1".to_string(),
            crate::orchestration_engine::uuid_v4(),
            "research auth".to_string(),
            "/tmp".to_string(),
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut child_found = None;
        while std::time::Instant::now() < deadline {
            if let Ok(c) = crate::orchestration_engine::open_state_rw() {
                let row: Option<(String, String)> = c
                    .query_row(
                        "SELECT thread_id, title FROM projection_threads \
                         WHERE parent_thread_id = 'claude-parent-1'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok();
                if row.is_some() {
                    child_found = row;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let (child_tid, child_title) = match child_found {
            Some(row) => row,
            None => panic!("claude subagent child thread never materialized"),
        };
        assert_eq!(child_title, "Research the auth flow");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut child_text = String::new();
        while std::time::Instant::now() < deadline {
            if let Ok(c) = crate::orchestration_engine::open_state_rw() {
                let text: Option<String> = c
                    .query_row(
                        "SELECT text FROM projection_thread_messages \
                         WHERE thread_id = ?1 AND role = 'assistant' ORDER BY created_at DESC LIMIT 1",
                        rusqlite::params![child_tid],
                        |r| r.get(0),
                    )
                    .ok();
                if let Some(t) = text {
                    // Child progress precedes the parent's final cumulative usage projection.
                    let completed = c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM projection_thread_activities
                         WHERE thread_id='claude-parent-1' AND kind='turn.completed')",
                        [],
                        |row| row.get::<_, bool>(0),
                    ).unwrap_or(false);
                    if completed && t.contains("token storage") {
                        child_text = t;
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        assert!(
            child_text.contains("Reading the login module"),
            "missing first progress: {child_text:?}"
        );
        assert!(
            child_text.contains("Checking token storage"),
            "missing second progress: {child_text:?}"
        );

        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        let configured: Option<String> = conn
            .query_row(
                concat!(
                    "SELECT payload_json FROM projection_thread_activities ",
                    "WHERE thread_id = 'claude-parent-1' AND kind = 'context-window.configured' ",
                    "ORDER BY sequence DESC LIMIT 1"
                ),
                [],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(
            configured.and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok()),
            Some(serde_json::json!({"cleared": true})),
        );
        let updated: Option<String> = conn
            .query_row(
                concat!(
                    "SELECT payload_json FROM projection_thread_activities ",
                    "WHERE thread_id = 'claude-parent-1' AND kind = 'context-window.updated' ",
                    "ORDER BY sequence DESC LIMIT 1"
                ),
                [],
                |r| r.get(0),
            )
            .ok();
        let updated = updated
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .expect("context usage activity");
        // The assistant request established the 7000-token context snapshot;
        // the result's cumulative total is preserved without replacing it.
        assert_eq!(updated["usedTokens"], serde_json::json!(7_000));
        assert_eq!(updated["totalProcessedTokens"], serde_json::json!(1_200_000));
        assert_eq!(updated["maxTokens"], serde_json::json!(1_000_000));
        assert_eq!(updated["provider"], serde_json::json!("claudeAgent"));
        assert_eq!(updated["claudeCache"]["model"], serde_json::json!("claude-opus-5"));
        assert_eq!(
            updated["claudeCache"]["lastRequest"]["messageId"],
            serde_json::json!("msg_1")
        );
        let update_count: i64 = conn
            .query_row(
                concat!(
                    "SELECT COUNT(*) FROM projection_thread_activities ",
                    "WHERE thread_id = 'claude-parent-1' AND kind = 'context-window.updated'"
                ),
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        assert!(
            update_count >= 2,
            "assistant and result usage should both project: {update_count}"
        );
        unsafe {
            for (key, value) in previous {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn claude_settings_put_nonmax_effort_in_flag_layer() {
        let low = super::selected_claude_settings(&serde_json::json!({
            "model": "claude-opus-4-8",
            "options": {"effort": "low", "fastMode": true},
        }));
        assert_eq!(low["effortLevel"], serde_json::json!("low"));
        assert_eq!(low["fastMode"], serde_json::json!(true));

        let max = super::selected_claude_settings(&serde_json::json!({
            "model": "claude-opus-4-8",
            "options": {"effort": "max"},
        }));
        assert!(max.get("effortLevel").is_none());

        let ultracode = super::selected_claude_settings(&serde_json::json!({
            "model": "claude-opus-4-8",
            "options": {"effort": "ultracode"},
        }));
        assert_eq!(ultracode["effortLevel"], serde_json::json!("xhigh"));
        assert_eq!(ultracode["ultracode"], serde_json::json!(true));
    }

    #[test]
    fn claude_model_options_match_static_capability_catalog() {
        let settings = |selection: serde_json::Value| {
            super::selected_claude_settings(&selection)
        };

        let sonnet_five_ultracode =
            settings(serde_json::json!({"model":"claude-sonnet-5","options":{"effort":"ultracode"}}));
        assert_eq!(
            sonnet_five_ultracode,
            serde_json::json!({"effortLevel":"xhigh","ultracode":true})
        );

        // Haiku 4.5 advertises no effort ladder, so adaptive effort is ignored.
        let haiku_effort =
            settings(serde_json::json!({"model":"claude-haiku-4-5","options":{"effort":"high"}}));
        assert!(haiku_effort.get("effortLevel").is_none());

        // ...but it is the one pre-adaptive model with a thinking toggle.
        let haiku_thinking =
            settings(serde_json::json!({"model":"claude-haiku-4-5","options":{"thinking":false}}));
        assert_eq!(
            haiku_thinking,
            serde_json::json!({"alwaysThinkingEnabled":false})
        );

        let sonnet_thinking = settings(
            serde_json::json!({"model":"claude-sonnet-4-6","options":{"thinking":false}}),
        );
        assert!(sonnet_thinking.get("alwaysThinkingEnabled").is_none());

        let opus_fast =
            settings(serde_json::json!({"model":"claude-opus-4-6","options":{"fastMode":true}}));
        assert_eq!(opus_fast, serde_json::json!({"fastMode":true}));

        let sonnet_fast =
            settings(serde_json::json!({"model":"claude-sonnet-4-6","options":{"fastMode":true}}));
        assert!(sonnet_fast.get("fastMode").is_none());
    }

    #[test]
    fn claude_model_capabilities_normalize_release_suffixes_and_gate_windows() {
        let dated_thinking = super::selected_claude_settings(&serde_json::json!({
            "model": "claude-haiku-4-5-20251001",
            "options": {"thinking": false},
        }));
        assert_eq!(
            dated_thinking,
            serde_json::json!({"alwaysThinkingEnabled":false})
        );

        let windowed = serde_json::json!({
            "model": "claude-opus-4-6",
            "options": {"autoCompactWindow": "1m"},
        });
        assert_eq!(
            super::selected_claude_settings(&windowed),
            serde_json::json!({"autoCompactWindow":1_000_000})
        );
        assert_eq!(
            super::selected_claude_model(&windowed).as_deref(),
            Some("claude-opus-4-6[1m]")
        );

        // Opus 4.5 predates the extended-context and adaptive-thinking lanes.
        let legacy = serde_json::json!({
            "model": "claude-opus-4-5",
            "options": {
                "autoCompactWindow": "1m",
                "thinking": true,
                "fastMode": true,
                "effort": "high",
            },
        });
        assert_eq!(
            super::selected_claude_settings(&legacy),
            serde_json::json!({"effortLevel":"high"})
        );
        assert_eq!(
            super::selected_claude_model(&legacy).as_deref(),
            Some("claude-opus-4-5")
        );
    }

    #[test]
    fn claude_flag_state_uses_gated_model_options() {
        let state = super::selected_claude_flag_state(&serde_json::json!({
            "model": "claude-sonnet-4-6",
            "options": {"thinking": false, "fastMode": true, "effort": "high"},
        }));
        assert_eq!(state.always_thinking_enabled, None);
        assert!(!state.fast_mode);
        assert_eq!(state.effort.as_deref(), Some("high"));
        assert!(!state.ultracode);
    }

    #[test]
    fn claude_model_capabilities_borrow_newest_family_for_unreleased_ids() {
        let future_opus = super::claude_model_capabilities(Some("claude-opus-6"));
        assert!(future_opus.supports_fast_mode);
        assert!(future_opus.efforts.contains(&"xhigh") && future_opus.efforts.contains(&"max"));

        let legacy = super::claude_model_capabilities(Some("claude-opus-4-4"));
        assert!(legacy.efforts.is_empty());
        assert!(!legacy.supports_fast_mode);
    }

    #[test]
    fn spawn_fixed_settings_exclude_live_flag_layer() {
        let settings = serde_json::json!({
            "alwaysThinkingEnabled": true,
            "effortLevel": "high",
            "fastMode": true,
            "ultracode": true,
            "autoCompactWindow": 1000000,
        });
        assert_eq!(
            super::spawn_fixed_claude_settings(&settings),
            serde_json::json!({"autoCompactWindow": 1000000})
        );
    }

    #[test]
    fn flag_settings_updates_match_live_claude_semantics() {
        let low = super::ClaudeFlagState {
            always_thinking_enabled: None,
            effort: Some("low".to_string()),
            ultracode: false,
            fast_mode: false,
        };
        let high_fast = super::ClaudeFlagState {
            always_thinking_enabled: Some(true),
            effort: Some("high".to_string()),
            ultracode: false,
            fast_mode: true,
        };
        let (thinking, combined) = super::claude_flag_settings_updates(&low, &high_fast);
        assert_eq!(
            thinking,
            Some(serde_json::json!({"alwaysThinkingEnabled": true}))
        );
        assert_eq!(
            combined,
            Some(serde_json::json!({"effortLevel": "high", "fastMode": true}))
        );

        let (thinking, combined) = super::claude_flag_settings_updates(&high_fast, &low);
        assert_eq!(
            thinking,
            Some(serde_json::json!({"alwaysThinkingEnabled": serde_json::Value::Null}))
        );
        assert_eq!(
            combined,
            Some(serde_json::json!({
                "effortLevel": "low",
                "fastMode": serde_json::Value::Null,
            }))
        );

        let ultracode = super::ClaudeFlagState {
            always_thinking_enabled: None,
            effort: Some("xhigh".to_string()),
            ultracode: true,
            fast_mode: false,
        };
        let xhigh = super::ClaudeFlagState {
            always_thinking_enabled: None,
            effort: Some("xhigh".to_string()),
            ultracode: false,
            fast_mode: false,
        };
        let (_, combined) = super::claude_flag_settings_updates(&ultracode, &xhigh);
        assert_eq!(
            combined,
            Some(serde_json::json!({"ultracode": serde_json::Value::Null}))
        );

        let max = super::ClaudeFlagState {
            always_thinking_enabled: None,
            effort: Some("max".to_string()),
            ultracode: false,
            fast_mode: false,
        };
        let (_, combined) = super::claude_flag_settings_updates(&max, &low);
        assert_eq!(combined, None, "max transitions must restart, not live-apply");
    }

    #[test]
    fn fast_mode_state_report_normalizes_result_payload() {
        let (signature, payload) = super::fast_mode_state_report(&serde_json::json!({
            "type": "result",
            "subtype": "success",
            "fast_mode_state": "off",
            "fast_mode_disabled_reason": "free",
        }))
        .expect("fast-mode report");
        assert_eq!(signature, "off:free");
        assert_eq!(payload["state"], serde_json::json!("off"));
        assert_eq!(payload["disabledReason"], serde_json::json!("free"));

        let (signature, payload) = super::fast_mode_state_report(&serde_json::json!({
            "fast_mode_state": "cooldown",
        }))
        .expect("cooldown report");
        assert_eq!(signature, "cooldown:");
        assert!(payload.get("disabledReason").is_none());
        assert!(super::fast_mode_state_report(&serde_json::json!({
            "fast_mode_state": "unexpected",
        }))
        .is_none());
    }

    #[test]
    fn context_window_budget_bootstraps_known_model_capacity() {
        assert_eq!(
            super::resolve_claude_model_context_window(Some("claude-opus-5")),
            Some(1_000_000.0)
        );
        assert_eq!(
            super::resolve_claude_model_context_window(Some("claude-opus-4-6")),
            Some(200_000.0)
        );
        assert_eq!(
            super::resolve_claude_model_context_window(Some("claude-opus-4-6[1m]")),
            Some(1_000_000.0)
        );
        assert_eq!(
            super::resolve_claude_model_context_window(Some("claude-opus-4-5")),
            Some(200_000.0)
        );
        assert_eq!(
            super::resolve_claude_model_context_window(Some("claude-haiku-4-5-20251001")),
            Some(200_000.0)
        );
        assert_eq!(super::resolve_claude_model_context_window(Some("unknown")), None);
    }

    #[test]
    fn claude_context_usage_warning_keys_match_upstream_policy() {
        assert!(claude_warning_keys(
            serde_json::json!({"input_tokens": 1_000}),
            Some(200_000.0),
            &[]
        )
        .is_empty());
        assert!(claude_warning_keys(
            serde_json::json!({
                "input_tokens": 5_000,
                "cache_creation_input_tokens": 55_000,
                "cache_read_input_tokens": 1_000,
            }),
            Some(200_000.0),
            &[]
        )
        .is_empty());
        assert_eq!(
            claude_warning_keys(
                serde_json::json!({"input_tokens": 2, "cache_read_input_tokens": 170_000}),
                Some(200_000.0),
                &[]
            ),
            vec!["near-window"]
        );
        assert_eq!(
            claude_warning_keys(
                serde_json::json!({"input_tokens": 2, "cache_read_input_tokens": 320_000}),
                Some(1_000_000.0),
                &[]
            ),
            vec!["large-prompt"]
        );
        assert_eq!(
            claude_warning_keys(
                serde_json::json!({"input_tokens": 190_000}),
                Some(200_000.0),
                &[]
            ),
            vec!["uncached-ingestion", "near-window"]
        );
        assert!(claude_warning_keys(
            serde_json::json!({"input_tokens": 190_000}),
            Some(200_000.0),
            &["uncached-ingestion", "near-window", "large-prompt"]
        )
        .is_empty());
        assert_eq!(
            claude_warning_keys(
                serde_json::json!({"input_tokens": 220_000}),
                Some(200_000.0),
                &["uncached-ingestion", "near-window"]
            ),
            vec!["large-prompt"]
        );
    }

    #[test]
    fn claude_context_usage_near_window_message_matches_upstream() {
        let empty = std::collections::HashSet::new();
        let decisions = super::decide_claude_context_usage_warnings(
            serde_json::json!({
                "input_tokens": 2,
                "cache_read_input_tokens": 170_000,
                "output_tokens": 5,
            })
            .as_object()
            .expect("usage"),
            Some(200_000.0),
            &empty,
        )
        .expect("near-window");
        assert_eq!(decisions.first.key, "near-window");
        assert_eq!(
            decisions.first.message,
            "Claude context is above 80% of the 200k auto-compact budget (~170k logical prompt tokens (~170k cached reads, 2 new/cache-write)). Consider compacting or starting a fresh thread; cached reads cost less than fresh input."
        );
    }

    #[test]
    fn claude_context_usage_uncached_message_matches_upstream() {
        let empty = std::collections::HashSet::new();
        let decisions = super::decide_claude_context_usage_warnings(
            serde_json::json!({"input_tokens": 190_000})
                .as_object()
                .expect("usage"),
            Some(200_000.0),
            &empty,
        )
        .expect("uncached warning");
        assert_eq!(decisions.first.key, "uncached-ingestion");
        assert_eq!(
            decisions.first.message,
            "Claude reported ~190k input tokens outside cache in one request, plus 0 cache writes and 0 cache reads. Input includes instructions, tool definitions, history and the current message; it is not a system-prompt measurement."
        );
        assert_eq!(
            decisions.second.expect("near-window follow-up").key,
            "near-window"
        );
    }

    #[test]
    fn claude_context_usage_large_prompt_message_matches_upstream() {
        let empty = std::collections::HashSet::new();
        let decisions = super::decide_claude_context_usage_warnings(
            serde_json::json!({"input_tokens": 2, "cache_read_input_tokens": 320_000})
                .as_object()
                .expect("usage"),
            Some(1_000_000.0),
            &empty,
        )
        .expect("large prompt warning");
        assert_eq!(decisions.first.key, "large-prompt");
        assert_eq!(
            decisions.first.message,
            "Claude is processing ~320k logical prompt tokens per request (~320k cached reads, 2 new/cache-write). Large active contexts can consume usage faster; cached reads cost less than fresh input."
        );
        assert!(decisions.second.is_none());
    }

    #[test]
    fn claude_context_usage_model_switch_clears_window_warnings_only() {
        let mut state = super::ClaudeContextUsageState::initial(None, &serde_json::json!({}));
        state
            .emitted_context_usage_warnings
            .extend(["uncached-ingestion", "near-window", "large-prompt"].map(str::to_string));
        state.reset_for_model(
            Some("claude-sonnet-5"),
            &serde_json::json!({"autoCompactWindow": 200_000}),
        );
        assert!(
            state.emitted_context_usage_warnings.contains("uncached-ingestion")
        );
        assert!(!state.emitted_context_usage_warnings.contains("near-window"));
        assert!(!state.emitted_context_usage_warnings.contains("large-prompt"));
    }

    #[test]
    fn claude_sdk_mirror_error_warning_matches_upstream() {
        assert_eq!(
            super::claude_data_warning("mirror_error"),
            Some("Claude could not sync part of this session's transcript.")
        );
    }

    #[test]
    fn claude_sdk_remaining_data_warnings_match_upstream() {
        assert_eq!(
            super::claude_data_warning("instruction_size_warning"),
            Some("Some Claude instructions exceeded the size limit.")
        );
        assert_eq!(
            super::claude_data_warning("session_writes_lost"),
            Some("Claude reported that some session data could not be saved.")
        );
        assert_eq!(
            super::claude_data_warning("file_attachments_missing"),
            Some("Claude reported that some file attachments are missing.")
        );
    }

    #[test]
    fn claude_quiet_system_subtypes_match_upstream() {
        for subtype in [
            "notification",
            "memory_recall",
            "memory_saved",
            "session_state_changed",
            "worker_shutting_down",
            "elicitation_complete",
            "control_request_progress",
            "plugin_install",
            "turn_duration",
            "agents_killed",
            "permission_retry",
            "ui_state",
        ] {
            assert!(super::is_quiet_claude_system_subtype(subtype));
        }
        assert!(!super::is_quiet_claude_system_subtype("mirror_error"));
        assert!(!super::is_quiet_claude_system_subtype("thinking_tokens"));
    }

    #[test]
    fn claude_data_warning_projection_shape_matches_upstream() {
        let message = "Claude could not sync part of this session's transcript.";
        let (summary, payload) = super::claude_runtime_warning_activity(message, None);
        assert_eq!(summary, "Runtime warning");
        assert_eq!(payload["message"], serde_json::json!(message));
        assert_eq!(payload["detail"], serde_json::json!(message));
        assert!(payload.get("data").is_none());
        assert!(payload.get("nativeEventType").is_none());
    }

    #[test]
    fn claude_informational_warning_filters_like_upstream() {
        let frame = |level: &str, content: &str, prevent: Option<bool>| {
            let mut frame = serde_json::json!({"type": "system", "subtype": "informational"});
            if !level.is_empty() {
                frame["level"] = serde_json::json!(level);
            }
            frame["content"] = serde_json::json!(content);
            if let Some(prevent) = prevent {
                frame["prevent_continuation"] = serde_json::json!(prevent);
            }
            frame
        };
        // Info lines only exist in Claude Code's verbose view.
        assert_eq!(super::claude_informational_warning(&frame("info", "Checking hooks", None)), None);
        // Empty content carries nothing to show.
        assert_eq!(super::claude_informational_warning(&frame("warning", "   ", None)), None);
        // A Stop hook's feedback is hidden unless it blocked continuation.
        assert_eq!(
            super::claude_informational_warning(&frame("notice", "Stop says: all good", None)),
            None
        );
        assert_eq!(
            super::claude_informational_warning(&frame(
                "notice",
                "  Stop says: tests still fail  ",
                Some(true),
            )),
            Some("Stop says: tests still fail")
        );
        assert_eq!(
            super::claude_informational_warning(&frame("warning", "PostToolUse hook flagged lint errors", None)),
            Some("PostToolUse hook flagged lint errors")
        );
        // Missing content never panics.
        assert_eq!(
            super::claude_informational_warning(&serde_json::json!({"type": "system"})),
            None
        );
    }

    #[test]
    fn claude_model_refusal_and_permission_warnings_match_upstream() {
        assert_eq!(
            super::claude_model_refusal_warning(
                &serde_json::json!({"subtype": "model_refusal_no_fallback", "content": "  The model declined this request.  "})
            ),
            Some("The model declined this request.")
        );
        assert_eq!(
            super::claude_model_refusal_warning(
                &serde_json::json!({"subtype": "model_refusal_no_fallback", "content": "  "})
            ),
            None
        );
        assert_eq!(
            super::claude_permission_denied_warning(&serde_json::json!({
                "subtype": "permission_denied",
                "tool_name": "Bash",
                "decision_reason": "The command could modify system settings.",
                "message": "Permission denied",
            })),
            "Bash was denied: The command could modify system settings."
        );
        // Falls back to the terse SDK message when no reviewer reason exists.
        assert_eq!(
            super::claude_permission_denied_warning(&serde_json::json!({
                "subtype": "permission_denied",
                "tool_name": "Bash",
                "decision_reason": "   ",
                "message": "Permission denied",
            })),
            "Bash was denied: Permission denied"
        );
        assert_eq!(
            super::claude_permission_denied_warning(&serde_json::json!({
                "subtype": "permission_denied",
                "tool_name": "Edit",
            })),
            "Edit was denied: Claude's automatic permission reviewer denied this action."
        );
    }

    #[test]
    fn claude_known_system_subtypes_cover_upstream_switch() {
        for subtype in [
            "init",
            "api_retry",
            "informational",
            "model_refusal_no_fallback",
            "permission_denied",
            "status",
            "compact_boundary",
            "hook_started",
            "hook_progress",
            "hook_response",
            "task_started",
            "task_progress",
            "task_notification",
            "task_updated",
            "files_persisted",
            "background_tasks_changed",
            "commands_changed",
            "model_refusal_fallback",
            "vcs_state_changed",
            "code_change_published",
        ] {
            assert!(super::is_known_claude_system_subtype(subtype), "{subtype}");
        }
        assert!(!super::is_known_claude_system_subtype("future_unknown_subtype"));
    }

    #[test]
    fn claude_background_task_notice_announces_only_non_ambient_additions() {
        let mut known = std::collections::HashSet::new();
        let terminal = std::collections::HashSet::new();
        let snapshot = |tasks: serde_json::Value| {
            serde_json::json!({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": tasks,
            })
        };

        let (notice, detail) = super::claude_background_task_notice(
            &mut known,
            &terminal,
            &snapshot(serde_json::json!([
                {"task_id": "bg-1", "task_type": "local_bash", "description": "sleep 120"}
            ])),
        )
        .expect("first snapshot announces");
        assert_eq!(notice, "sleep 120");
        assert_eq!(detail["tasks"][0]["task_id"], serde_json::json!("bg-1"));
        assert_eq!(detail["subtype"], serde_json::json!("background_tasks_changed"));

        // Same task plus one ambient addition: only the non-ambient addition is
        // announced, and the ambient task is left out of the notice's task list.
        let (notice, detail) = super::claude_background_task_notice(
            &mut known,
            &terminal,
            &snapshot(serde_json::json!([
                {"task_id": "bg-1", "task_type": "local_bash", "description": "sleep 120"},
                {"task_id": "bg-2", "task_type": "subagent", "description": "beta"},
                {"task_id": "bg-amb", "task_type": "monitor", "description": "watch logs", "ambient": true}
            ])),
        )
        .expect("only bg-2 is announced");
        assert_eq!(notice, "beta");
        let task_ids: Vec<&str> = detail["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .collect();
        assert_eq!(task_ids, vec!["bg-1", "bg-2"]);

        // An ambient-only addition announces nothing.
        assert!(super::claude_background_task_notice(
            &mut known,
            &terminal,
            &snapshot(serde_json::json!([
                {"task_id": "bg-1", "task_type": "local_bash", "description": "sleep 120"},
                {"task_id": "bg-2", "task_type": "subagent", "description": "beta"},
                {"task_id": "bg-amb", "task_type": "monitor", "description": "watch logs", "ambient": true},
                {"task_id": "bg-amb-2", "task_type": "local_bash", "description": "index", "ambient": true}
            ])),
        )
        .is_none());

        // Removal-only change announces nothing.
        assert!(super::claude_background_task_notice(
            &mut known,
            &terminal,
            &snapshot(serde_json::json!([
                {"task_id": "bg-2", "task_type": "subagent", "description": "beta"}
            ])),
        )
        .is_none());

        // A terminal task never resurrects in a later snapshot.
        let mut terminal = std::collections::HashSet::new();
        terminal.insert("bg-2".to_string());
        assert!(super::claude_background_task_notice(
            &mut known,
            &terminal,
            &snapshot(serde_json::json!([
                {"task_id": "bg-2", "task_type": "subagent", "description": "beta"}
            ])),
        )
        .is_none());
    }

    #[test]
    fn claude_background_task_notice_collapses_multiple_additions() {
        let mut known = std::collections::HashSet::new();
        let terminal = std::collections::HashSet::new();
        let (notice, _) = super::claude_background_task_notice(
            &mut known,
            &terminal,
            &serde_json::json!({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [
                    {"task_id": "a", "task_type": "local_bash", "description": "one"},
                    {"task_id": "b", "task_type": "local_bash", "description": "two"},
                    {"task_id": "c", "task_type": "local_bash"}
                ]
            }),
        )
        .expect("multiple additions announce together");
        assert_eq!(notice, "3 tasks: one, two, local_bash");
    }

    #[test]
    fn claude_background_notice_projects_as_moved_to_background() {
        let detail = serde_json::json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [{"task_id": "bg-1"}],
        });
        let (summary, payload) =
            super::claude_runtime_warning_activity("sleep 120", Some(&detail));
        assert_eq!(summary, "Moved to background");
        assert_eq!(
            payload["nativeEventType"],
            serde_json::json!("background_tasks_changed")
        );
        assert_eq!(payload["data"], detail);
    }

    fn claude_warning_keys(
        usage: serde_json::Value,
        budget: Option<f64>,
        emitted: &[&str],
    ) -> Vec<String> {
        let emitted: std::collections::HashSet<String> =
            emitted.iter().map(|key| key.to_string()).collect();
        let decisions = super::decide_claude_context_usage_warnings(
            usage.as_object().expect("usage object"),
            budget,
            &emitted,
        );
        let mut keys = Vec::new();
        if let Some(decisions) = decisions {
            keys.push(decisions.first.key.to_string());
            if let Some(second) = decisions.second {
                keys.push(second.key.to_string());
            }
        }
        keys
    }

    #[test]
    fn claude_live_context_usage_snapshot_prefers_auto_compact_threshold() {
        let usage = serde_json::json!({
            "categories": [],
            "totalTokens": 220_000,
            "maxTokens": 1_000_000,
            "rawMaxTokens": 1_000_000,
            "percentage": 22,
            "gridRows": [],
            "model": "claude-sonnet-5",
            "memoryFiles": [],
            "mcpTools": [],
            "agents": [],
            "autoCompactThreshold": 200_000,
            "isAutoCompactEnabled": true,
            "apiUsage": {
                "input_tokens": 10_000,
                "output_tokens": 2_000,
                "cache_creation_input_tokens": 5_000,
                "cache_read_input_tokens": 105_000,
            },
        });
        let snapshot = super::snapshot_from_claude_context_usage(&usage, Some(535_000.0))
            .expect("live context usage snapshot");
        assert_eq!(
            snapshot,
            serde_json::json!({
                "usedTokens": 200_000,
                "lastUsedTokens": 220_000,
                "maxTokens": 200_000,
                "usedPercent": 100,
                "totalProcessedTokens": 535_000,
                "inputTokens": 120_000,
                "lastInputTokens": 120_000,
                "cachedInputTokens": 105_000,
                "lastCachedInputTokens": 105_000,
                "outputTokens": 2_000,
                "lastOutputTokens": 2_000,
                "compactsAutomatically": true,
            })
        );
        assert!(super::context_window_usage_is_reportable(&snapshot));
        assert!(super::snapshot_from_claude_context_usage(
            &serde_json::json!({"commands": [], "models": []}),
            None,
        )
        .is_none());
    }

    #[test]
    fn claude_context_usage_state_tracks_live_threshold_and_window() {
        let settings = serde_json::json!({"autoCompactWindow": 400_000});
        let mut state =
            super::ClaudeContextUsageState::initial(Some("claude-opus-5"), &settings);
        assert_eq!(
            state.effective_budget(&settings, Some("claude-opus-5")),
            400_000.0
        );
        state.observe_live_context_usage(&serde_json::json!({
            "rawMaxTokens": 1_000_000,
            "autoCompactThreshold": 200_000,
        }));
        assert_eq!(state.last_known_context_window, Some(1_000_000.0));
        assert_eq!(state.last_known_auto_compact_threshold, Some(200_000.0));
        assert_eq!(
            state.effective_budget(&settings, Some("claude-opus-5")),
            200_000.0
        );
        state.observe_result_context_window(Some(&serde_json::json!({
            "claude-opus-5": {"contextWindow": 200_000}
        })));
        assert_eq!(
            state.last_known_context_window,
            Some(1_000_000.0),
            "stale result window never downgrades live capacity"
        );
        state.reset_for_model(Some("claude-opus-4-6"), &settings);
        assert_eq!(state.last_known_context_window, Some(200_000.0));
        assert_eq!(state.last_known_auto_compact_threshold, Some(400_000.0));
    }

    #[test]
    fn context_usage_control_timeout_disables_future_requests() {
        let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
        let (_, frames) = std::sync::mpsc::channel::<serde_json::Value>();
        let reader = super::ClaudeStdout {
            frames,
            pending: std::sync::Arc::new(std::sync::Mutex::new(super::ControlPending {
                waiters: std::collections::HashMap::new(),
                closed: false,
            })),
        };
        let mut enabled = true;
        let outcome = super::finish_context_usage_request(
            &reader,
            "req-1",
            &rx,
            &mut enabled,
            std::time::Duration::from_millis(20),
        );
        assert!(outcome.is_none());
        assert!(!enabled);
        drop(tx);

        let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
        let mut enabled = true;
        tx.send(serde_json::json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": "req-2", "error": "unsupported"},
        }))
        .unwrap();
        assert!(super::finish_context_usage_request(
            &reader,
            "req-2",
            &rx,
            &mut enabled,
            std::time::Duration::from_millis(20),
        )
        .is_none());
        assert!(enabled, "control errors do not disable future requests");

        let (tx, rx) = std::sync::mpsc::channel::<serde_json::Value>();
        let mut enabled = true;
        tx.send(serde_json::json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "req-3",
                "response": {"totalTokens": 1},
            },
        }))
        .unwrap();
        let value = super::finish_context_usage_request(
            &reader,
            "req-3",
            &rx,
            &mut enabled,
            std::time::Duration::from_millis(20),
        )
        .expect("success response");
        assert_eq!(value["totalTokens"], serde_json::json!(1));
        assert!(enabled);
    }

    #[test]
    fn merge_claude_token_usage_snapshot_preserves_context_and_lifts_total() {
        let merged = super::merge_claude_token_usage_snapshot(
            &serde_json::json!({
                "usedTokens": 190_000,
                "lastUsedTokens": 190_000,
                "maxTokens": 200_000,
            }),
            Some(&serde_json::json!({
                "usedTokens": 200_000,
                "lastUsedTokens": 200_000,
                "totalProcessedTokens": 535_000,
                "maxTokens": 200_000,
            })),
            Some(200_000.0),
        );
        assert_eq!(
            merged,
            serde_json::json!({
                "usedTokens": 190_000,
                "lastUsedTokens": 190_000,
                "totalProcessedTokens": 535_000,
                "maxTokens": 200_000,
            })
        );

        let clamped = super::merge_claude_token_usage_snapshot(
            &serde_json::json!({
                "usedTokens": 250_000,
                "lastUsedTokens": 300_000,
                "maxTokens": 1_000_000,
            }),
            None,
            Some(200_000.0),
        );
        assert_eq!(clamped["usedTokens"], serde_json::json!(200_000));
        assert_eq!(clamped["lastUsedTokens"], serde_json::json!(200_000));
        assert_eq!(clamped["maxTokens"], serde_json::json!(200_000));
        assert_eq!(clamped["totalProcessedTokens"], serde_json::json!(250_000));
    }

    #[test]
    fn claude_request_usage_counts_response_growth_once_and_settles_turns() {
        let mut accounting = super::ClaudeTokenAccounting::default();
        assert_eq!(
            accounting.record_request_usage(Some("msg_1"), Some(7_000.0), 3_000.0),
            7_000.0
        );
        assert_eq!(accounting.processed_token_total, 7_000.0);
        assert_eq!(
            accounting.record_request_usage(Some("msg_1"), Some(7_000.0), 3_000.0),
            0.0
        );
        assert_eq!(
            accounting.record_request_usage(Some("msg_1"), Some(7_500.0), 3_000.0),
            500.0
        );
        assert_eq!(accounting.processed_token_total, 7_500.0);
        assert_eq!(accounting.request_usage.unsettled_cache_read_tokens(), 3_000.0);

        accounting.request_usage.settle_turn();
        assert_eq!(accounting.request_usage.unsettled_cache_read_tokens(), 0.0);
        // The settled response tail stays ignored, even if delivery repeats it.
        assert_eq!(
            accounting.record_request_usage(Some("msg_1"), Some(9_999.0), 3_000.0),
            0.0
        );
        assert_eq!(
            accounting.record_request_usage(Some("msg_2"), Some(20.0), 0.0),
            20.0
        );
        assert_eq!(accounting.processed_token_total, 7_520.0);
    }

    #[test]
    fn claude_result_leg_usage_treats_zeroed_usage_as_explicit_zero() {
        let zeroed = super::claude_result_leg_usage(
            Some(&serde_json::json!({"input_tokens": 0, "output_tokens": 0})),
            200_000.0,
        );
        assert!(zeroed.snapshot.is_none());
        assert_eq!(zeroed.processed_tokens, Some(0.0));
        assert_eq!(zeroed.cache_read_tokens, None);

        let usage = serde_json::json!({
            "input_tokens": 4,
            "cache_creation_input_tokens": 2_715,
            "cache_read_input_tokens": 21_144,
            "output_tokens": 679,
        });
        let leg = super::claude_result_leg_usage(Some(&usage), 200_000.0);
        assert_eq!(leg.processed_tokens, Some(24_542.0));
        assert_eq!(leg.cache_read_tokens, Some(21_144.0));
        assert_eq!(
            leg.snapshot.as_ref().and_then(|snapshot| snapshot["usedTokens"].as_f64()),
            Some(24_542.0)
        );
    }

    #[test]
    fn claude_result_accounting_stays_monotonic_across_retried_legs() {
        let mut accounting = super::ClaudeTokenAccounting::default();
        let mut retried_processed = 0.0;
        let mut retried_cache_reads = 0.0;
        let first_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({
                "input_tokens": 100,
                "cache_read_input_tokens": 40,
                "output_tokens": 20,
            })),
            1_000_000.0,
        );
        accounting.fold_retried_leg(
            &first_leg,
            &mut retried_processed,
            &mut retried_cache_reads,
        );
        assert_eq!(accounting.processed_token_total, 160.0);
        assert_eq!(retried_processed, 160.0);
        assert_eq!(retried_cache_reads, 40.0);

        let second_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({"total_tokens": 60})),
            1_000_000.0,
        );
        accounting.fold_retried_leg(
            &second_leg,
            &mut retried_processed,
            &mut retried_cache_reads,
        );
        assert_eq!(accounting.processed_token_total, 220.0);
        assert_eq!(retried_processed, 220.0);

        let final_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({"total_tokens": 140})),
            1_000_000.0,
        );
        let total = accounting.settle_result(true, &final_leg, retried_processed);
        assert_eq!(total, Some(360.0));
        assert_eq!(accounting.processed_token_total, 360.0);
        assert_eq!(accounting.processed_token_result_baseline, 360.0);
    }

    #[test]
    fn claude_result_accounting_completed_can_correct_down_failed_retains_estimate() {
        let mut completed = super::ClaudeTokenAccounting::default();
        completed.record_request_usage(Some("msg_1"), Some(500.0), 0.0);
        let lower_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({"total_tokens": 300})),
            1_000_000.0,
        );
        assert_eq!(
            completed.settle_result(true, &lower_leg, 0.0),
            Some(300.0)
        );

        let mut failed = super::ClaudeTokenAccounting::default();
        failed.record_request_usage(Some("msg_1"), Some(500.0), 0.0);
        let low_failed_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({"total_tokens": 100})),
            1_000_000.0,
        );
        assert_eq!(
            failed.settle_result(false, &low_failed_leg, 0.0),
            Some(500.0)
        );
        assert_eq!(failed.processed_token_result_baseline, 500.0);
    }

    #[test]
    fn claude_turn_usage_snapshot_merges_live_context_and_carries_cache() {
        let live = serde_json::json!({
            "totalTokens": 220_000,
            "maxTokens": 1_000_000,
            "rawMaxTokens": 1_000_000,
            "autoCompactThreshold": 200_000,
            "isAutoCompactEnabled": true,
            "apiUsage": {
                "input_tokens": 10_000,
                "output_tokens": 2_000,
                "cache_creation_input_tokens": 5_000,
                "cache_read_input_tokens": 105_000,
            },
        });
        let result_snapshot = serde_json::json!({
            "usedTokens": 1_000_000,
            "lastUsedTokens": 1_000_000,
            "totalProcessedTokens": 1_200_000,
            "maxTokens": 1_000_000,
        });
        let cache = serde_json::json!({"model": "claude-opus-5"});
        let snapshot = super::build_claude_turn_usage_snapshot(
            "current",
            true,
            Some(535_000.0),
            Some(&result_snapshot),
            None,
            Some(&live),
            Some(200_000.0),
            Some(&cache),
        )
        .expect("turn usage snapshot");
        assert_eq!(snapshot["usedTokens"], serde_json::json!(200_000));
        assert_eq!(snapshot["lastUsedTokens"], serde_json::json!(200_000));
        assert_eq!(snapshot["totalProcessedTokens"], serde_json::json!(535_000));
        assert_eq!(snapshot["tokenAccountingVersion"], serde_json::json!(1));
        assert_eq!(snapshot["claudeCache"], cache);
        assert_eq!(snapshot["compactsAutomatically"], serde_json::json!(true));

        let accounting_only = super::build_claude_turn_usage_snapshot(
            "awaiting-fresh-assistant",
            true,
            Some(350_000.0),
            Some(&result_snapshot),
            None,
            Some(&live),
            Some(200_000.0),
            Some(&cache),
        )
        .expect("accounting-only snapshot");
        assert_eq!(
            accounting_only,
            serde_json::json!({
                "usedTokens": 0,
                "tokenAccountingVersion": 1,
                "totalProcessedTokens": 350_000,
                "claudeCache": cache,
            })
        );
    }

    #[test]
    fn claude_request_usage_reset_forgets_settled_tail_and_cache_reads() {
        let mut request_usage = super::ClaudeRequestUsage::default();
        assert_eq!(request_usage.add("msg_1", 7_000.0, 3_000.0), 7_000.0);
        request_usage.settle_turn();
        assert_eq!(request_usage.unsettled_cache_read_tokens(), 0.0);
        assert_eq!(request_usage.add("msg_1", 9_999.0, 3_000.0), 0.0);

        request_usage.reset();
        assert_eq!(request_usage.unsettled_cache_read_tokens(), 0.0);
        assert_eq!(request_usage.add("msg_1", 7_000.0, 3_000.0), 7_000.0);
        assert_eq!(request_usage.unsettled_cache_read_tokens(), 3_000.0);
    }

    #[test]
    fn claude_conversation_reset_advances_baseline_and_clears_request_tracking() {
        let mut accounting = super::ClaudeTokenAccounting::default();
        accounting.record_request_usage(Some("msg_1"), Some(500.0), 40.0);
        let first_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({"total_tokens": 500})),
            1_000_000.0,
        );
        assert_eq!(
            accounting.settle_result(true, &first_leg, 0.0),
            Some(500.0)
        );
        accounting.record_request_usage(Some("msg_2"), Some(100.0), 10.0);
        assert_eq!(accounting.processed_token_total, 600.0);
        assert_eq!(accounting.processed_token_result_baseline, 500.0);

        accounting.reset_conversation();
        assert_eq!(accounting.processed_token_total, 600.0);
        assert_eq!(accounting.processed_token_result_baseline, 600.0);
        assert_eq!(accounting.request_usage.unsettled_cache_read_tokens(), 0.0);

        // The discarded conversation's settled identities count fresh again.
        assert_eq!(
            accounting.record_request_usage(Some("msg_1"), Some(500.0), 20.0),
            500.0
        );
        assert_eq!(accounting.processed_token_total, 1_100.0);
        let next_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({"total_tokens": 25})),
            1_000_000.0,
        );
        assert_eq!(
            accounting.settle_result(true, &next_leg, 0.0),
            Some(625.0)
        );
        assert_eq!(accounting.processed_token_result_baseline, 625.0);
    }

    #[test]
    fn duplicate_result_uuid_dedupes_only_immediate_nonempty_replay() {
        let mut last = None;
        assert!(!super::is_duplicate_result_uuid(&mut last, Some("result-1")));
        assert_eq!(last.as_deref(), Some("result-1"));

        // A replay of the same non-empty uuid is dropped and keeps the state.
        assert!(super::is_duplicate_result_uuid(&mut last, Some("result-1")));
        assert_eq!(last.as_deref(), Some("result-1"));

        // A different uuid advances the identity.
        assert!(!super::is_duplicate_result_uuid(&mut last, Some("result-2")));
        assert_eq!(last.as_deref(), Some("result-2"));
        assert!(!super::is_duplicate_result_uuid(&mut last, Some("result-1")));
        assert_eq!(last.as_deref(), Some("result-1"));
    }

    #[test]
    fn missing_or_empty_result_uuid_never_dedupes_but_replaces_identity() {
        let mut last = Some("result-1".to_string());
        assert!(!super::is_duplicate_result_uuid(&mut last, None));
        assert_eq!(last, None);
        // The previous identity is cleared, so it is accepted again.
        assert!(!super::is_duplicate_result_uuid(&mut last, Some("result-1")));

        // Empty string is falsy upstream: never dedupes, stored as "".
        assert!(!super::is_duplicate_result_uuid(&mut last, Some("")));
        assert_eq!(last.as_deref(), Some(""));
        assert!(!super::is_duplicate_result_uuid(&mut last, Some("")));
        assert_eq!(last.as_deref(), Some(""));
    }

    #[test]
    fn claude_conversation_reset_strips_only_cache_evidence() {
        let cleared = super::without_claude_cache(serde_json::json!({
            "usedTokens": 7_000,
            "totalProcessedTokens": 9_000,
            "claudeCache": {"model": "claude-opus-5"},
        }));
        assert!(cleared.get("claudeCache").is_none());
        assert_eq!(cleared["usedTokens"], serde_json::json!(7_000));
        assert_eq!(cleared["totalProcessedTokens"], serde_json::json!(9_000));
    }

    fn claude_result_fixture(
        input: f64,
        output: f64,
        reads: f64,
        writes: f64,
        cost: f64,
        web_search_requests: f64,
        thinking: f64,
    ) -> serde_json::Value {
        serde_json::json!({
            "total_cost_usd": super::json_token_number(cost),
            "modelUsage": {
                "sonnet": {
                    "inputTokens": super::json_token_number(input),
                    "outputTokens": super::json_token_number(output),
                    "thinkingTokens": super::json_token_number(thinking),
                    "cacheReadInputTokens": super::json_token_number(reads),
                    "cacheCreationInputTokens": super::json_token_number(writes),
                    "costUSD": super::json_token_number(cost),
                    "webSearchRequests": super::json_token_number(web_search_requests),
                    "contextWindow": 200000,
                    "maxOutputTokens": 64000,
                }
            }
        })
    }

    #[test]
    fn claude_turn_result_usage_subtracts_previous_result_and_starts_fresh() {
        let first = claude_result_fixture(6.0, 211.0, 86_202.0, 43_334.0, 0.192_698_4, 2.0, 100.0);
        let next = claude_result_fixture(8.0, 239.0, 129_623.0, 43_334.0, 0.2018, 5.0, 120.0);
        let baseline = super::claude_result_usage_baseline(&first);
        let usage = super::claude_turn_result_usage(&next, Some(&baseline));
        let row = &usage.model_usage["sonnet"];
        assert_eq!(row["inputTokens"], serde_json::json!(2));
        assert_eq!(row["outputTokens"], serde_json::json!(28));
        assert_eq!(row["thinkingTokens"], serde_json::json!(20));
        assert_eq!(row["cacheReadInputTokens"], serde_json::json!(43_421));
        assert_eq!(row["cacheCreationInputTokens"], serde_json::json!(0));
        assert_eq!(row["webSearchRequests"], serde_json::json!(3));
        assert_eq!(row["contextWindow"], serde_json::json!(200_000));
        assert_eq!(row["maxOutputTokens"], serde_json::json!(64_000));
        let expected_cost = 0.2018 - 0.192_698_4;
        assert!((row["costUSD"].as_f64().unwrap() - expected_cost).abs() < 1e-9);
        assert!(
            (usage.total_cost_usd.as_ref().unwrap().as_f64().unwrap() - expected_cost).abs() < 1e-9
        );

        let fresh = super::claude_turn_result_usage(&first, None);
        assert_eq!(fresh.model_usage, first["modelUsage"]);
        let reset = super::claude_turn_result_usage(
            &first,
            Some(&super::claude_result_usage_baseline(
                &claude_result_fixture(100.0, 200.0, 300.0, 400.0, 1.0, 0.0, 0.0),
            )),
        );
        assert_eq!(reset.model_usage["sonnet"]["inputTokens"], serde_json::json!(6));
        let empty_previous = super::claude_turn_result_usage(
            &first,
            Some(&super::claude_result_usage_baseline(&serde_json::json!({
                "total_cost_usd": 0.0,
                "modelUsage": {}
            }))),
        );
        assert_eq!(empty_previous.model_usage, first["modelUsage"]);

        let repeated = super::claude_turn_result_usage(
            &first,
            Some(&super::claude_result_usage_baseline(&first)),
        );
        assert_eq!(repeated.total_cost_usd, Some(serde_json::json!(0)));
        assert_eq!(repeated.model_usage["sonnet"]["inputTokens"], serde_json::json!(0));
        assert_eq!(repeated.model_usage["sonnet"]["outputTokens"], serde_json::json!(0));
    }

    #[test]
    fn claude_result_usage_baseline_resumes_and_resets_by_identity() {
        let first = claude_result_fixture(10.0, 20.0, 30.0, 40.0, 0.1, 0.0, 0.0);
        let next = claude_result_fixture(15.0, 25.0, 35.0, 42.0, 0.2, 1.0, 3.0);
        let later = claude_result_fixture(18.0, 27.0, 38.0, 44.0, 0.3, 2.0, 5.0);

        let mut resumed = super::ClaudeTokenAccounting::default();
        resumed.mark_resumed_process();
        assert!(
            resumed.observe_result_usage(&first).is_none(),
            "the first resumed result only becomes the baseline"
        );
        let delta = resumed.observe_result_usage(&next).expect("delta after baseline");
        assert_eq!(delta.model_usage["sonnet"]["inputTokens"], serde_json::json!(5));
        assert!(
            (delta.total_cost_usd.as_ref().unwrap().as_f64().unwrap() - 0.1).abs() < 1e-9
        );
        assert!(!resumed.result_usage_may_include_resumed_totals);

        resumed.observe_session_identity("session-b");
        let fresh = resumed.observe_result_usage(&later).expect("fresh identity");
        assert_eq!(fresh.model_usage["sonnet"]["inputTokens"], serde_json::json!(18));
        assert_eq!(fresh.total_cost_usd, Some(serde_json::json!(0.3)));

        let mut reset = super::ClaudeTokenAccounting::default();
        reset.observe_session_identity("session-a");
        assert!(reset.observe_result_usage(&first).is_some());
        reset.record_request_usage(Some("m1"), Some(10.0), 0.0);
        reset.reset_conversation();
        assert!(reset.result_usage_baseline.is_none());
        assert_eq!(reset.processed_token_turn_baseline, reset.processed_token_total);
        assert_eq!(
            reset.processed_token_result_baseline,
            reset.processed_token_total
        );
        let after_clear = reset.observe_result_usage(&next).expect("after clear");
        assert_eq!(after_clear.model_usage["sonnet"]["inputTokens"], serde_json::json!(15));
    }

    #[test]
    fn claude_settlement_reports_main_loop_tokens_and_cache_reads() {
        let mut completed = super::ClaudeTokenAccounting::default();
        completed.begin_turn();
        completed.record_request_usage(Some("msg_1"), Some(100.0), 60.0);
        let completed_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({
                "input_tokens": 40,
                "cache_read_input_tokens": 60,
                "output_tokens": 0,
            })),
            1_000_000.0,
        );
        let settlement = completed.settle_result_metrics(
            true,
            true,
            false,
            &completed_leg,
            0.0,
            0.0,
        );
        assert_eq!(settlement.total_processed_tokens, Some(100.0));
        assert_eq!(settlement.main_loop_tokens, 100.0);
        assert_eq!(settlement.main_loop_cache_read_tokens, 60.0);

        completed.begin_turn();
        completed.record_request_usage(Some("msg_2"), Some(10.0), 8.0);
        let empty_leg = super::ClaudeResultLeg {
            snapshot: None,
            processed_tokens: None,
            cache_read_tokens: None,
        };
        let resultless =
            completed.settle_result_metrics(false, false, false, &empty_leg, 0.0, 0.0);
        assert_eq!(resultless.total_processed_tokens, Some(110.0));
        assert_eq!(resultless.main_loop_tokens, 10.0);
        assert_eq!(resultless.main_loop_cache_read_tokens, 8.0);

        let mut retried = super::ClaudeTokenAccounting::default();
        retried.begin_turn();
        retried.record_request_usage(Some("msg_1"), Some(100.0), 0.0);
        let first_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({
                "input_tokens": 100,
                "cache_read_input_tokens": 20,
                "output_tokens": 0,
            })),
            1_000_000.0,
        );
        let mut carried_processed = 0.0;
        let mut carried_cache = 0.0;
        retried.fold_retried_leg(&first_leg, &mut carried_processed, &mut carried_cache);
        let final_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({
                "input_tokens": 30,
                "cache_read_input_tokens": 5,
                "output_tokens": 0,
            })),
            1_000_000.0,
        );
        let retried_settlement = retried.settle_result_metrics(
            true,
            true,
            false,
            &final_leg,
            carried_processed,
            carried_cache,
        );
        assert_eq!(retried_settlement.total_processed_tokens, Some(155.0));
        assert_eq!(retried_settlement.main_loop_tokens, 155.0);
        assert_eq!(retried_settlement.main_loop_cache_read_tokens, 25.0);

        let mut failed = super::ClaudeTokenAccounting::default();
        failed.begin_turn();
        failed.record_request_usage(Some("msg_1"), Some(40.0), 12.0);
        let failed_leg = super::claude_result_leg_usage(
            Some(&serde_json::json!({
                "input_tokens": 40,
                "cache_read_input_tokens": 30,
                "output_tokens": 0,
            })),
            1_000_000.0,
        );
        let failed_settlement =
            failed.settle_result_metrics(false, true, false, &failed_leg, 0.0, 0.0);
        assert_eq!(failed_settlement.main_loop_cache_read_tokens, 12.0);
    }

    #[test]
    fn claude_turn_completed_accounting_emits_versioned_metadata_and_deltas() {
        let first = claude_result_fixture(10.0, 20.0, 30.0, 40.0, 1.0, 0.0, 0.0);
        let next = claude_result_fixture(15.0, 25.0, 35.0, 42.0, 2.0, 1.0, 3.0);

        let mut accounting = super::ClaudeTokenAccounting::default();
        let first_payload =
            super::claude_turn_completed_accounting(&mut accounting, Some(&first), 130.0, 60.0);
        assert_eq!(first_payload["tokenAccountingVersion"], serde_json::json!(1));
        assert_eq!(first_payload["mainLoopTokens"], serde_json::json!(130));
        assert_eq!(first_payload["mainLoopCacheReadTokens"], serde_json::json!(60));
        assert_eq!(first_payload["claudeResultObserved"], serde_json::json!(true));
        assert_eq!(first_payload["modelUsage"], first["modelUsage"]);
        assert_eq!(first_payload["totalCostUsd"], serde_json::json!(1));

        let next_payload =
            super::claude_turn_completed_accounting(&mut accounting, Some(&next), 70.0, 5.0);
        assert_eq!(next_payload["modelUsage"]["sonnet"]["inputTokens"], serde_json::json!(5));
        assert_eq!(next_payload["modelUsage"]["sonnet"]["thinkingTokens"], serde_json::json!(3));
        assert_eq!(next_payload["totalCostUsd"], serde_json::json!(1));

        let resultless =
            super::claude_turn_completed_accounting(&mut accounting, None, 10.0, 0.0);
        assert_eq!(resultless["tokenAccountingVersion"], serde_json::json!(1));
        assert_eq!(resultless["mainLoopTokens"], serde_json::json!(10));
        assert_eq!(resultless["mainLoopCacheReadTokens"], serde_json::json!(0));
        assert_eq!(resultless["claudeResultObserved"], serde_json::json!(false));
        assert!(resultless.get("modelUsage").is_none());
        assert!(resultless.get("totalCostUsd").is_none());

        let mut resumed = super::ClaudeTokenAccounting::default();
        resumed.mark_resumed_process();
        let resumed_baseline =
            super::claude_turn_completed_accounting(&mut resumed, Some(&first), 130.0, 60.0);
        assert_eq!(resumed_baseline["claudeResultObserved"], serde_json::json!(true));
        assert!(resumed_baseline.get("modelUsage").is_none());
        assert!(resumed_baseline.get("totalCostUsd").is_none());
        let after_resume =
            super::claude_turn_completed_accounting(&mut resumed, Some(&next), 70.0, 5.0);
        assert_eq!(
            after_resume["modelUsage"]["sonnet"]["inputTokens"],
            serde_json::json!(5)
        );
    }

    #[test]
    fn claude_api_error_status_matches_upstream_pattern() {
        assert_eq!(super::claude_api_error_status("API Error: 401"), Some(401));
        assert_eq!(
            super::claude_api_error_status("failed: API Error: 503 retry"),
            Some(503)
        );
        assert_eq!(super::claude_api_error_status("prefix API Error: 200"), Some(200));
        assert_eq!(super::claude_api_error_status("xAPI Error: 401"), None);
        assert_eq!(super::claude_api_error_status("API Error: 4010"), None);
        assert_eq!(super::claude_api_error_status("API Error: 600"), None);
        assert_eq!(
            super::claude_api_error_status("API Error: 700 then API Error: 404"),
            None
        );
    }

    #[test]
    fn claude_assistant_error_frame_captures_code_status_and_edge_block() {
        let rate_limit = serde_json::json!({
            "type": "assistant",
            "error": "rate_limit",
            "message": {
                "content": [
                    {"type": "tool_use", "input": {"text": "API Error: 500"}},
                    {"type": "text", "text": "API Error: 429 Overloaded"}
                ]
            }
        });
        let captured = super::claude_assistant_error_from_frame(&rate_limit, 0).expect("error");
        assert_eq!(captured.code, "rate_limit");
        assert_eq!(captured.http_status, Some(429));
        assert_eq!(
            captured.message,
            "Claude rate limit reached. Wait briefly, then retry."
        );

        let expired_login = serde_json::json!({
            "type": "assistant",
            "error": "authentication_failed",
            "message": {
                "content": [
                    {"type": "text", "text": "API Error: 401 Unauthorized"}
                ]
            }
        });
        let captured =
            super::claude_assistant_error_from_frame(&expired_login, 0).expect("error");
        assert_eq!(captured.code, "authentication_failed");
        assert_eq!(captured.http_status, Some(401));
        assert!(super::can_retry_expired_login(Some(&captured), false, true));

        let edge_blocked = serde_json::json!({
            "type": "assistant",
            "error": "authentication_failed",
            "message": {
                "content": [
                    {"type": "text", "text": "Attention Required! | Cloudflare (HTTP 403)"}
                ]
            }
        });
        let captured =
            super::claude_assistant_error_from_frame(&edge_blocked, 2).expect("error");
        assert_eq!(captured.code, "edge_blocked");
        assert_eq!(captured.http_status, Some(403));
        assert_eq!(
            captured.message,
            "Anthropic's Cloudflare edge temporarily blocked the request (HTTP 403), still blocked after 2 automatic retries. Your Claude login is fine; send a message to continue."
        );

        let diagnostic = serde_json::json!({
            "type": "assistant",
            "error": "server_error",
            "message": {
                "content": [
                    {"type": "text", "text": "[ede_diagnostic] result_type=tool stop_reason=end\nAPI Error: 502"}
                ]
            }
        });
        let captured = super::claude_assistant_error_from_frame(&diagnostic, 0).expect("error");
        assert_eq!(captured.code, "server_error");
        assert_eq!(captured.http_status, Some(502));
        assert_eq!(
            captured.message,
            "Claude returned a server error. Retry in a moment."
        );

        assert!(
            super::claude_assistant_error_from_frame(&serde_json::json!({"type": "assistant"}), 0)
                .is_none()
        );
        assert!(
            super::claude_assistant_error_from_frame(
                &serde_json::json!({"type": "assistant", "error": ""}),
                0
            )
            .is_none()
        );
    }

    #[test]
    fn claude_turn_completed_payload_projects_diagnostics_and_usage_limit() {
        let result = claude_result_fixture(10.0, 20.0, 30.0, 40.0, 1.0, 0.0, 0.0);
        let mut accounting = super::ClaudeTokenAccounting::default();
        let assistant_error = super::ClaudeAssistantError {
            code: "rate_limit".to_string(),
            message: "Claude rate limit reached. Wait briefly, then retry.".to_string(),
            http_status: None,
        };
        let usage_windows = crate::usage_limit::claude_usage_limit_windows(
            &serde_json::json!({"windows": {}}),
            &serde_json::json!({
                "rate_limit_info": {
                    "status": "rejected",
                    "rateLimitType": "five_hour",
                    "resetsAt": 1_800_000_000
                }
            }),
            1_000_000,
        )
        .expect("usage windows");
        let expected_reset_at =
            crate::usage_limit::usage_limit_reset_at(&usage_windows, 1_000_000).expect("reset");
        let payload = super::claude_turn_completed_payload(
            &mut accounting,
            Some(&result),
            130.0,
            60.0,
            &super::ClaudeTurnCompletionDiagnostics {
                assistant_error: Some(&assistant_error),
                failed: true,
                usage_windows: &usage_windows,
                now_ms: 1_000_000,
            },
        );
        assert_eq!(payload["tokenAccountingVersion"], serde_json::json!(1));
        assert_eq!(payload["mainLoopTokens"], serde_json::json!(130));
        assert_eq!(payload["mainLoopCacheReadTokens"], serde_json::json!(60));
        assert_eq!(payload["claudeResultObserved"], serde_json::json!(true));
        assert_eq!(payload["modelUsage"], result["modelUsage"]);
        assert_eq!(payload["errorCode"], serde_json::json!("rate_limit"));
        assert!(payload.get("httpStatus").is_none());
        assert_eq!(
            payload["usageLimit"],
            serde_json::json!({"resetAt": expected_reset_at})
        );

        let mut completed_accounting = super::ClaudeTokenAccounting::default();
        let completed = super::claude_turn_completed_payload(
            &mut completed_accounting,
            Some(&result),
            130.0,
            60.0,
            &super::ClaudeTurnCompletionDiagnostics {
                assistant_error: Some(&assistant_error),
                failed: false,
                usage_windows: &usage_windows,
                now_ms: 1_000_000,
            },
        );
        assert_eq!(completed["errorCode"], serde_json::json!("rate_limit"));
        assert!(completed.get("usageLimit").is_none());

        let mut empty_accounting = super::ClaudeTokenAccounting::default();
        let empty_windows = serde_json::json!({"windows": {}});
        let no_reset = super::claude_turn_completed_payload(
            &mut empty_accounting,
            Some(&result),
            130.0,
            60.0,
            &super::ClaudeTurnCompletionDiagnostics {
                assistant_error: Some(&assistant_error),
                failed: true,
                usage_windows: &empty_windows,
                now_ms: 1_000_000,
            },
        );
        assert_eq!(no_reset["usageLimit"], serde_json::json!({"resetAt": null}));

        let mut clean_accounting = super::ClaudeTokenAccounting::default();
        let clean = super::claude_turn_completed_payload(
            &mut clean_accounting,
            Some(&result),
            130.0,
            60.0,
            &super::ClaudeTurnCompletionDiagnostics {
                assistant_error: None,
                failed: true,
                usage_windows: &usage_windows,
                now_ms: 1_000_000,
            },
        );
        assert!(clean.get("errorCode").is_none());
        assert!(clean.get("httpStatus").is_none());
        assert!(clean.get("usageLimit").is_none());

        let mut auth_accounting = super::ClaudeTokenAccounting::default();
        let auth_error = super::ClaudeAssistantError {
            code: "authentication_failed".to_string(),
            message: "Claude is not authenticated. Run `claude auth login --claudeai`, then retry."
                .to_string(),
            http_status: Some(401),
        };
        let auth_payload = super::claude_turn_completed_payload(
            &mut auth_accounting,
            Some(&result),
            130.0,
            60.0,
            &super::ClaudeTurnCompletionDiagnostics {
                assistant_error: Some(&auth_error),
                failed: true,
                usage_windows: &usage_windows,
                now_ms: 1_000_000,
            },
        );
        assert_eq!(
            auth_payload["errorCode"],
            serde_json::json!("authentication_failed")
        );
        assert_eq!(auth_payload["httpStatus"], serde_json::json!(401));
        assert!(auth_payload.get("usageLimit").is_none());
    }

    #[test]
    fn claude_assistant_error_restart_codes_match_upstream() {
        for code in [
            "authentication_failed",
            "oauth_org_not_allowed",
            "account_on_hold",
            "verification_required",
            "billing_error",
            "cloud_credential_error",
        ] {
            assert!(
                super::claude_assistant_error_requires_process_restart(code),
                "{code} must retire the live Claude process"
            );
        }
        for code in [
            "edge_blocked",
            "rate_limit",
            "overloaded",
            "invalid_request",
            "model_not_found",
            "server_error",
            "max_output_tokens",
            "unknown",
            "",
        ] {
            assert!(
                !super::claude_assistant_error_requires_process_restart(code),
                "{code} must keep the reusable Claude session"
            );
        }
    }

    #[test]
    fn claude_turn_process_disposition_keeps_non_auth_sessions() {
        for code in [
            "authentication_failed",
            "oauth_org_not_allowed",
            "account_on_hold",
            "verification_required",
            "billing_error",
            "cloud_credential_error",
        ] {
            let error = super::ClaudeAssistantError {
                code: code.to_string(),
                message: "account error".to_string(),
                http_status: Some(401),
            };
            assert!(
                !super::claude_turn_keeps_live_process(false, false, true, Some(&error)),
                "{code} must retire after a failed result"
            );
            assert!(
                !super::claude_turn_keeps_live_process(false, true, false, Some(&error)),
                "{code} must retire after an interrupted leg"
            );
        }

        let edge_blocked = super::ClaudeAssistantError {
            code: "edge_blocked".to_string(),
            message: "edge".to_string(),
            http_status: Some(403),
        };
        let rate_limit = super::ClaudeAssistantError {
            code: "rate_limit".to_string(),
            message: "rate limit".to_string(),
            http_status: Some(429),
        };
        assert!(super::claude_turn_keeps_live_process(
            false,
            false,
            true,
            Some(&edge_blocked)
        ));
        assert!(super::claude_turn_keeps_live_process(
            false,
            false,
            true,
            Some(&rate_limit)
        ));
        assert!(super::claude_turn_keeps_live_process(
            false,
            true,
            true,
            Some(&rate_limit)
        ));
        assert!(super::claude_turn_keeps_live_process(true, false, true, None));
        assert!(super::claude_turn_keeps_live_process(false, true, false, None));
        assert!(super::claude_turn_keeps_live_process(false, false, true, None));
        assert!(!super::claude_turn_keeps_live_process(false, false, false, None));
    }

    fn claude_test_python() -> Option<String> {
        for name in ["python3", "python"] {
            let Ok(output) = std::process::Command::new(name)
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
            else {
                continue;
            };
            if output.status.success() {
                let executable = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !executable.is_empty() {
                    return Some(executable);
                }
            }
        }
        None
    }

    fn claude_test_log_lines(path: &std::path::Path) -> usize {
        std::fs::read_to_string(path)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
            .unwrap_or(0)
    }

    struct FakeClaudeHarness {
        home: std::path::PathBuf,
        start_log: std::path::PathBuf,
        exit_log: std::path::PathBuf,
        refresh_log: std::path::PathBuf,
        prompt_log: std::path::PathBuf,
        threads: Vec<String>,
        saved_env: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl FakeClaudeHarness {
        fn new(label: &str) -> Option<Self> {
            let python = claude_test_python()?;
            let unique = format!(
                "synara-claude-process-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
            );
            let home = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(home.join("userdata")).ok()?;
            let start_log = home.join("starts.log");
            let exit_log = home.join("exits.log");
            let refresh_log = home.join("refreshes.log");
            let prompt_log = home.join("prompts.log");
            let script_path = home.join("fake_claude.py");
            let start_lit = format!("{:?}", start_log.to_string_lossy().as_ref());
            let exit_lit = format!("{:?}", exit_log.to_string_lossy().as_ref());
            let refresh_lit = format!("{:?}", refresh_log.to_string_lossy().as_ref());
            let prompt_lit = format!("{:?}", prompt_log.to_string_lossy().as_ref());
            let script = r#"import json, os, sys, time
START_LOG = __START_LOG__
EXIT_LOG = __EXIT_LOG__
REFRESH_LOG = __REFRESH_LOG__
PROMPT_LOG = __PROMPT_LOG__

def log_line(path, text):
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(text + "\n")

if len(sys.argv) >= 3 and sys.argv[1] == "auth" and sys.argv[2] == "status":
    log_line(REFRESH_LOG, str(os.getpid()))
    sys.exit(0)

log_line(START_LOG, str(os.getpid()))
out = sys.stdout

def emit(value):
    out.write(json.dumps(value) + "\n")
    out.flush()

def user_text(message):
    for block in message.get("message", {}).get("content", []):
        if isinstance(block, dict) and block.get("type") == "text":
            return block.get("text", "")
    return ""

ALWAYS_AUTHFAIL = False
ACTIVE_SLOW = False

def emit_auth_failure():
    emit({
        "type": "assistant",
        "error": "authentication_failed",
        "message": {"id": "msg-err", "content": [
            {"type": "text", "text": "API Error: 401 Unauthorized"}]},
    })
    emit({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": True,
        "result": "authentication failed",
        "session_id": "fake-claude-session",
    })

try:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except Exception:
            continue
        kind = message.get("type")
        if kind == "control_request":
            request = message.get("request", {})
            if request.get("subtype") == "interrupt":
                if ACTIVE_SLOW:
                    ACTIVE_SLOW = False
                    emit({
                        "type": "result",
                        "subtype": "error_during_execution",
                        "is_error": True,
                        "result": "Request interrupted by user",
                        "errors": ["Request interrupted by user"],
                        "session_id": "fake-claude-session",
                    })
                continue
            if request.get("subtype") == "get_context_usage":
                response = {}
            else:
                response = {"commands": [], "models": [], "agents": []}
            emit({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": message.get("request_id"),
                    "response": response,
                },
            })
            continue
        if kind != "user":
            continue
        text = user_text(message)
        log_line(PROMPT_LOG, text)
        emit({"type": "system", "subtype": "init", "session_id": "fake-claude-session", "tools": []})
        if "waitinterrupt" in text:
            ACTIVE_SLOW = True
            emit({
                "type": "assistant",
                "message": {"id": "msg-waiting", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "working"}]},
            })
        elif "authfail" in text:
            ALWAYS_AUTHFAIL = True
            emit_auth_failure()
        elif "refreshauth" in text:
            emit_auth_failure()
        elif ALWAYS_AUTHFAIL and "login token had expired" in text:
            emit_auth_failure()
        elif "apiretry" in text:
            for attempt in (1, 2, 3):
                emit({
                    "type": "system",
                    "subtype": "api_retry",
                    "attempt": attempt,
                    "max_retries": 3,
                    "error_status": 503,
                    "error": "overloaded",
                    "session_id": "fake-claude-session",
                })
            emit({
                "type": "system",
                "subtype": "api_retry",
                "attempt": 1,
                "max_retries": 10,
                "error_status": 429,
                "error": "rate_limit",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "assistant",
                "message": {"id": "msg-ok", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result",
                "subtype": "success",
                "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "ratequota" in text:
            emit({
                "type": "assistant",
                "error": "rate_limit",
                "api_error_params": {
                    "rate_limit_info": {
                        "status": "rejected",
                        "rateLimitType": "five_hour",
                        "resetsAt": int(time.time()) + 3600,
                    },
                },
                "message": {"id": "msg-err", "content": [
                    {"type": "text", "text": "API Error: 429 rate limited"}]},
            })
            emit({
                "type": "result",
                "subtype": "success",
                "is_error": True,
                "result": "You've hit your limit.",
                "session_id": "fake-claude-session",
            })
        elif "ratefail" in text:
            emit({
                "type": "assistant",
                "error": "rate_limit",
                "message": {"id": "msg-err", "content": [
                    {"type": "text", "text": "API Error: 429 rate limited"}]},
            })
            emit({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": True,
                "result": "rate limited",
                "session_id": "fake-claude-session",
            })
        elif "edgeblock" in text:
            emit({
                "type": "assistant",
                "error": "authentication_failed",
                "message": {"id": "msg-err", "content": [
                    {"type": "text", "text": "Attention Required! | Cloudflare (HTTP 403)"}]},
            })
            emit({
                "type": "result",
                "subtype": "error_during_execution",
                "is_error": True,
                "result": "edge blocked",
                "session_id": "fake-claude-session",
            })
        elif "datawarnings" in text:
            for subtype in (
                "thinking_tokens",
                "notification",
                "memory_recall",
                "ui_state",
                "turn_duration",
                "future_unknown_subtype",
            ):
                emit({"type": "system", "subtype": subtype, "session_id": "fake-claude-session"})
            emit({"type": "system", "subtype": "mirror_error", "error": "SessionStore append failed", "session_id": "fake-claude-session"})
            emit({"type": "system", "subtype": "instruction_size_warning", "session_id": "fake-claude-session"})
            emit({"type": "system", "subtype": "session_writes_lost", "session_id": "fake-claude-session"})
            emit({"type": "system", "subtype": "file_attachments_missing", "session_id": "fake-claude-session"})
            emit({
                "type": "assistant",
                "message": {"id": "msg-ok", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result",
                "subtype": "success",
                "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "warningnotices" in text:
            for line in (
                {"level": "info", "content": "Checking hooks"},
                {"level": "notice", "content": "Stop says: all good"},
                {"level": "warning", "content": "PostToolUse hook flagged lint errors"},
                {"level": "notice", "content": "Stop says: tests still fail", "prevent_continuation": True},
            ):
                emit({
                    "type": "system",
                    "subtype": "informational",
                    "session_id": "fake-claude-session",
                    **line,
                })
            emit({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bg-1", "task_type": "local_bash", "description": "sleep 120"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [
                    {"task_id": "bg-1", "task_type": "local_bash", "description": "sleep 120"},
                    {"task_id": "bg-2", "task_type": "subagent", "description": "beta"},
                    {"task_id": "bg-amb", "task_type": "monitor", "description": "watch logs", "ambient": True},
                ],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [
                    {"task_id": "bg-1", "task_type": "local_bash", "description": "sleep 120"},
                    {"task_id": "bg-2", "task_type": "subagent", "description": "beta"},
                    {"task_id": "bg-amb", "task_type": "monitor", "description": "watch logs", "ambient": True},
                    {"task_id": "bg-amb-2", "task_type": "local_bash", "description": "index", "ambient": True},
                ],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bg-2", "task_type": "subagent", "description": "beta"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system",
                "subtype": "permission_denied",
                "tool_name": "Sentinel",
                "decision_reason": "end of stream",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system",
                "subtype": "model_refusal_no_fallback",
                "original_model": "claude-fable-5-2",
                "content": "The model declined this request.",
                "session_id": "fake-claude-session",
            })
            for _ in range(2):
                emit({"type": "system", "subtype": "future_unknown_subtype", "session_id": "fake-claude-session"})
                emit({"type": "not_a_real_message_type", "session_id": "fake-claude-session"})
            emit({
                "type": "assistant",
                "message": {"id": "msg-ok", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result",
                "subtype": "success",
                "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "streamtoolitems" in text:
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "message_start", "message": {"id": "msg-stream-tool-1"}},
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_stream_bash",
                                      "name": "Bash", "input": {}},
                },
            })
            for chunk in (
                '{"command":"echo',
                ' hi","description":"Print hi"}',
            ):
                emit({
                    "type": "stream_event",
                    "session_id": "fake-claude-session",
                    "event": {
                        "type": "content_block_delta", "index": 0,
                        "delta": {"type": "input_json_delta", "partial_json": chunk},
                    },
                })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "content_block_stop", "index": 0},
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 1,
                    "content_block": {"type": "tool_use", "id": "toolu_stream_read",
                                      "name": "Read", "input": {}},
                },
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_delta", "index": 1,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": '{"file_path":"C:/tmp/x.txt"}',
                    },
                },
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "content_block_stop", "index": 1},
            })
            emit({
                "type": "assistant",
                "message": {"id": "msg-stream-tool-2", "model": "claude-opus-5", "content": [
                    {"type": "tool_use", "id": "toolu_stream_bash", "name": "Bash",
                     "input": {"command": "echo hi", "description": "Print hi"}},
                    {"type": "tool_use", "id": "toolu_stream_read", "name": "Read",
                     "input": {"file_path": "C:/tmp/x.txt"}},
                ]},
            })
            for content in ("hi", "duplicate"):
                emit({
                    "type": "user",
                    "session_id": "fake-claude-session",
                    "message": {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_stream_bash",
                         "content": content},
                    ]},
                })
            emit({
                "type": "result", "subtype": "success", "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "streamtooloutput" in text:
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "message_start", "message": {"id": "msg-output-1"}},
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_output_bash",
                                      "name": "Bash", "input": {"command": "echo hi"}},
                },
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 1,
                    "content_block": {"type": "tool_use", "id": "toolu_output_write",
                                      "name": "Write", "input": {"file_path": "C:/tmp/out.txt"}},
                },
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "content_block_stop", "index": 0},
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "content_block_stop", "index": 1},
            })
            emit({
                "type": "user",
                "session_id": "fake-claude-session",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_output_bash",
                     "content": "command output"},
                    {"type": "tool_result", "tool_use_id": "toolu_output_write",
                     "content": "x" * 25000},
                ]},
            })
            emit({
                "type": "result", "subtype": "success", "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "streamtodowrite" in text:
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "message_start", "message": {"id": "msg-todo-stream-1"}},
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_todo_stream",
                                      "name": "TodoWrite", "input": {}},
                },
            })
            for chunk in (
                '{"todos":[',
                '{"content":"first","status":"pending","activeForm":"First"}',
                ',',
                '{"content":"second","status":"in_progress","activeForm":"Seconding"}',
                ']}',
                '\n',
            ):
                emit({
                    "type": "stream_event",
                    "session_id": "fake-claude-session",
                    "event": {
                        "type": "content_block_delta", "index": 0,
                        "delta": {"type": "input_json_delta", "partial_json": chunk},
                    },
                })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "content_block_stop", "index": 0},
            })
            emit({
                "type": "assistant",
                "message": {"id": "msg-todo-stream-2", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "Tasks updated."},
                    {"type": "tool_use", "id": "toolu_todo_stream", "name": "TodoWrite",
                     "input": {"todos": [
                         {"content": "first", "status": "pending", "activeForm": "First"},
                         {"content": "second", "status": "in_progress", "activeForm": "Seconding"},
                     ]}},
                    {"type": "tool_use", "id": "toolu_todo_plain", "name": "TodoWrite",
                     "input": {"todos": [
                         {"content": "plain frame task", "status": "completed"},
                     ]}},
                ]},
            })
            emit({
                "type": "result", "subtype": "success", "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "streamtaskownership" in text:
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "message_start", "message": {"id": "msg-stream-1"}},
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_stream_outer",
                                      "name": "Task", "input": {}},
                },
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_delta", "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": '{"description":"Stream outer","subagent_type":"worker-low","prompt":"run"}',
                    },
                },
            })
            emit({
                "type": "stream_event",
                "session_id": "fake-claude-session",
                "event": {"type": "content_block_stop", "index": 0},
            })
            emit({
                "type": "system", "subtype": "task_started", "task_id": "stream-task-outer",
                "tool_use_id": "toolu_stream_outer", "task_type": "local_agent",
                "subagent_type": "worker-low", "is_backgrounded": False,
                "description": "Stream outer", "session_id": "fake-claude-session",
            })
            emit({
                "type": "stream_event", "parent_tool_use_id": "toolu_stream_outer",
                "session_id": "fake-claude-session",
                "event": {"type": "message_start", "message": {"id": "msg-stream-sub-1"}},
            })
            emit({
                "type": "stream_event", "parent_tool_use_id": "toolu_stream_outer",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_stream_bash",
                                      "name": "Bash", "input": {}},
                },
            })
            emit({
                "type": "stream_event", "parent_tool_use_id": "toolu_stream_outer",
                "session_id": "fake-claude-session",
                "event": {
                    "type": "content_block_delta", "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": '{"command":"sleep 3 && echo stream","description":"Stream bash job","run_in_background":true}',
                    },
                },
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "stream-bash-bg", "task_type": "local_bash",
                           "description": "Stream bash job"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_started", "task_id": "stream-bash-bg",
                "tool_use_id": "toolu_stream_bash", "task_type": "local_bash",
                "is_backgrounded": True, "description": "Stream bash job",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_updated", "task_id": "stream-bash-bg",
                "patch": {"status": "completed"}, "session_id": "fake-claude-session",
            })
            emit({
                "type": "assistant",
                "message": {"id": "msg-stream-done", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result", "subtype": "success", "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "taskownership" in text:
            emit({
                "type": "assistant",
                "message": {"id": "msg-task-1", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "Delegating."},
                    {"type": "tool_use", "id": "toolu_outer", "name": "Task",
                     "input": {"description": "Outer worker", "prompt": "Run the background command.",
                               "subagent_type": "worker-low"}},
                ]},
            })
            emit({
                "type": "system", "subtype": "task_started", "task_id": "task-outer",
                "tool_use_id": "toolu_outer", "task_type": "local_agent",
                "subagent_type": "worker-low", "is_backgrounded": False,
                "description": "Outer worker", "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_updated", "task_id": "task-outer",
                "patch": {"status": "paused"}, "session_id": "fake-claude-session",
            })
            emit({
                "type": "assistant", "parent_tool_use_id": "toolu_outer",
                "message": {"id": "msg-sub-1", "content": [
                    {"type": "text", "text": "Working on background job."},
                    {"type": "tool_use", "id": "toolu_bg_bash", "name": "Bash",
                     "input": {"command": "sleep 3 && echo bg",
                               "description": "Sleep briefly then echo bg",
                               "run_in_background": True}},
                ]},
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bash-bg", "task_type": "local_bash",
                           "description": "Sleep briefly then echo bg"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_started", "task_id": "bash-bg",
                "tool_use_id": "toolu_bg_bash", "task_type": "local_bash",
                "is_backgrounded": True, "description": "Sleep briefly then echo bg",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_progress", "task_id": "bash-bg",
                "tool_use_id": "toolu_bg_bash", "description": "Running sleep",
                "last_tool_name": "Bash", "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_updated", "task_id": "bash-bg",
                "patch": {"status": "completed"}, "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_progress", "task_id": "bash-bg",
                "tool_use_id": "toolu_bg_bash", "description": "late dropped",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bash-bg", "task_type": "local_bash",
                           "description": "Sleep briefly then echo bg"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "assistant",
                "message": {"id": "msg-task-done", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result", "subtype": "success", "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "backgroundresurface" in text:
            emit({
                "type": "system", "subtype": "task_updated", "task_id": "bg-race",
                "patch": {"is_backgrounded": True}, "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bg-race", "task_type": "local_bash", "description": "sleep 5"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bg-returning", "task_type": "local_bash",
                           "description": "first background run"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_updated", "task_id": "bg-returning",
                "patch": {"is_backgrounded": False}, "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_updated", "task_id": "bg-returning",
                "patch": {"is_backgrounded": True}, "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bg-returning", "task_type": "local_bash",
                           "description": "second background run"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "task_notification", "task_id": "bg-returning",
                "status": "completed", "summary": "done",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "background_tasks_changed",
                "tasks": [{"task_id": "bg-returning", "task_type": "local_bash",
                           "description": "third background run"}],
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "system", "subtype": "future_unknown_subtype",
                "session_id": "fake-claude-session",
            })
            emit({
                "type": "assistant",
                "message": {"id": "msg-bg-done", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result", "subtype": "success", "result": "done",
                "session_id": "fake-claude-session",
            })
        elif "contextwarn" in text:
            for suffix in ("1", "2"):
                emit({
                    "type": "assistant",
                    "message": {
                        "id": "assistant-ctx-" + suffix,
                        "content": [{"type": "text", "text": "working"}],
                        "usage": {
                            "input_tokens": 2,
                            "cache_read_input_tokens": 170000,
                            "output_tokens": 5,
                        },
                    },
                })
            emit({
                "type": "result",
                "subtype": "success",
                "result": "done",
                "session_id": "fake-claude-session",
            })
        else:
            emit({
                "type": "assistant",
                "message": {"id": "msg-ok", "model": "claude-opus-5", "content": [
                    {"type": "text", "text": "claude done"}]},
            })
            emit({
                "type": "result",
                "subtype": "success",
                "result": "done",
                "session_id": "fake-claude-session",
            })
finally:
    with open(EXIT_LOG, "a", encoding="utf-8") as handle:
        handle.write(str(os.getpid()) + "\n")
"#
            .replace("__START_LOG__", &start_lit)
            .replace("__EXIT_LOG__", &exit_lit)
            .replace("__REFRESH_LOG__", &refresh_lit)
            .replace("__PROMPT_LOG__", &prompt_lit);
            std::fs::write(&script_path, script).ok()?;
            let (wrapper_path, wrapper) = if cfg!(windows) {
                (
                    home.join("claude.cmd"),
                    format!(
                        "@echo off\r\n\"{python}\" \"{}\" %*\r\n",
                        script_path.display()
                    ),
                )
            } else {
                (
                    home.join("claude"),
                    format!(
                        "#!/bin/sh\n\"{python}\" \"{}\" \"$@\"\n",
                        script_path.display()
                    ),
                )
            };
            std::fs::write(&wrapper_path, wrapper).ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    &wrapper_path,
                    std::fs::Permissions::from_mode(0o755),
                )
                .ok()?;
            }
            let saved_env = ["SYNARA_HOME", "SYNARA_CLAUDE_CLI", "SYNARA_CLAUDE_EDGE_RETRY_DELAYS_MS"]
                .into_iter()
                .map(|key| (key, std::env::var_os(key)))
                .collect::<Vec<_>>();
            unsafe {
                std::env::set_var("SYNARA_HOME", &home);
                std::env::set_var("SYNARA_CLAUDE_CLI", &wrapper_path);
                std::env::set_var("SYNARA_CLAUDE_EDGE_RETRY_DELAYS_MS", "0");
            }
            Some(Self {
                home,
                start_log,
                exit_log,
                refresh_log,
                prompt_log,
                threads: Vec::new(),
                saved_env,
            })
        }

        fn create_thread(&mut self, thread_id: &str) {
            let conn = crate::orchestration_engine::open_state_rw().expect("open state");
            crate::migrations::run_pending(&conn).expect("migrations");
            let project_id = format!("project-{thread_id}");
            conn.execute(
                "INSERT OR REPLACE INTO projection_projects \
                 (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
                 VALUES (?1, 'project', 'Claude process test', ?2, '[]', \
                         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                rusqlite::params![project_id, self.home.to_string_lossy().to_string()],
            )
            .expect("insert project");
            drop(conn);
            let mut command = serde_json::Map::new();
            command.insert("type".into(), serde_json::json!("thread.create"));
            command.insert(
                "commandId".into(),
                serde_json::json!(crate::orchestration_engine::uuid_v4()),
            );
            command.insert("threadId".into(), serde_json::json!(thread_id));
            command.insert("projectId".into(), serde_json::json!(project_id));
            command.insert("title".into(), serde_json::json!("Claude process test"));
            command.insert(
                "createdAt".into(),
                serde_json::json!("2026-01-01T00:00:01.000Z"),
            );
            crate::orchestration_engine::thread_create(&command).expect("thread.create");
            self.threads.push(thread_id.to_string());
        }

        fn start_turn(&self, thread_id: &str, turn_id: &str, text: &str) {
            super::start_turn_with_id(
                thread_id.to_string(),
                crate::orchestration_engine::uuid_v4(),
                text.to_string(),
                self.home.to_string_lossy().to_string(),
                Some(turn_id.to_string()),
            );
        }

        fn start_turn_with_environment(
            &self,
            thread_id: &str,
            turn_id: &str,
            text: &str,
            environment: serde_json::Value,
        ) {
            let mut overrides = super::ClaudeTurnOverrides::default();
            overrides.model_selection = Some(serde_json::json!({"provider": "claudeAgent"}));
            overrides.environment = Some(environment);
            super::start_turn_with_config(
                thread_id.to_string(),
                crate::orchestration_engine::uuid_v4(),
                text.to_string(),
                self.home.to_string_lossy().to_string(),
                Some(turn_id.to_string()),
                overrides,
            );
        }

        fn wait_turn_state(&self, thread_id: &str, turn_id: &str) -> String {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if let Ok(conn) = crate::orchestration_engine::open_state_rw() {
                    let state: Option<String> = conn
                        .query_row(
                            "SELECT state FROM projection_turns WHERE thread_id=?1 AND turn_id=?2",
                            rusqlite::params![thread_id, turn_id],
                            |row| row.get(0),
                        )
                        .ok();
                    if let Some(state) = state {
                        if state != "running" {
                            return state;
                        }
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "turn {turn_id} did not settle"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }

        fn wait_parked(&self, thread_id: &str) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let parked = super::PARKED
                    .lock()
                    .map(|map| map.contains_key(thread_id))
                    .unwrap_or(false);
                if parked {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "thread {thread_id} was not parked"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }

        fn wait_exit_log_lines(&self, expected: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if claude_test_log_lines(&self.exit_log) >= expected {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "expected {expected} exited fake Claude processes"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }

    impl Drop for FakeClaudeHarness {
        fn drop(&mut self) {
            for thread_id in &self.threads {
                super::drop_thread_resources(thread_id);
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if claude_test_log_lines(&self.exit_log) >= claude_test_log_lines(&self.start_log) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            for (key, value) in self.saved_env.drain(..) {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn claude_turn_completed_activity(thread_id: &str, turn_id: &str) -> Option<serde_json::Value> {
        let conn = crate::orchestration_engine::open_state_rw().ok()?;
        let raw: String = conn
            .query_row(
                "SELECT payload_json FROM projection_thread_activities \
                 WHERE thread_id=?1 AND turn_id=?2 AND kind='turn.completed' \
                 ORDER BY sequence DESC LIMIT 1",
                rusqlite::params![thread_id, turn_id],
                |row| row.get(0),
            )
            .ok()?;
        serde_json::from_str(&raw).ok()
    }

    #[derive(Debug)]
    struct ClaudeActivityRow {
        sequence: i64,
        tone: String,
        kind: String,
        summary: String,
        payload: serde_json::Value,
    }

    fn claude_turn_activity_rows(thread_id: &str, turn_id: &str) -> Vec<ClaudeActivityRow> {
        claude_activity_rows_with_where(
            "SELECT sequence, tone, kind, summary, payload_json FROM projection_thread_activities \
             WHERE thread_id=?1 AND turn_id=?2 ORDER BY sequence ASC",
            rusqlite::params![thread_id, turn_id],
        )
    }

    fn claude_thread_activity_rows(thread_id: &str) -> Vec<ClaudeActivityRow> {
        claude_activity_rows_with_where(
            "SELECT sequence, tone, kind, summary, payload_json FROM projection_thread_activities \
             WHERE thread_id=?1 ORDER BY sequence ASC",
            rusqlite::params![thread_id],
        )
    }

    fn claude_activity_rows_with_where(
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Vec<ClaudeActivityRow> {
        let Ok(conn) = crate::orchestration_engine::open_state_rw() else {
            return Vec::new();
        };
        let Ok(mut statement) = conn.prepare(sql) else {
            return Vec::new();
        };
        statement
            .query_map(params, |row| {
                let payload_json: String = row.get(4)?;
                let payload =
                    serde_json::from_str(&payload_json).unwrap_or(serde_json::Value::Null);
                Ok(ClaudeActivityRow {
                    sequence: row.get(0)?,
                    tone: row.get(1)?,
                    kind: row.get(2)?,
                    summary: row.get(3)?,
                    payload,
                })
            })
            .ok()
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    #[test]
    fn claude_expired_login_detection_and_refreshable_env_match_upstream() {
        assert!(super::is_claude_expired_login_error(
            "authentication_failed",
            Some(401)
        ));
        // A Cloudflare edge block (403) and a missing login (no API call) are not expiries.
        assert!(!super::is_claude_expired_login_error(
            "authentication_failed",
            Some(403)
        ));
        assert!(!super::is_claude_expired_login_error(
            "authentication_failed",
            None
        ));
        assert!(!super::is_claude_expired_login_error(
            "billing_error",
            Some(401)
        ));
        assert!(!super::is_claude_expired_login_error(
            "edge_blocked",
            Some(401)
        ));

        let env = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect::<Vec<_>>()
        };
        assert!(super::claude_login_is_refreshable(&env(&[(
            "HOME",
            "/home/user"
        )])));
        assert!(super::claude_login_is_refreshable(&env(&[(
            "ANTHROPIC_API_KEY",
            "  "
        )])));
        assert!(!super::claude_login_is_refreshable(&env(&[(
            "ANTHROPIC_API_KEY",
            "sk-test"
        )])));
        assert!(!super::claude_login_is_refreshable(&env(&[(
            "ANTHROPIC_AUTH_TOKEN",
            "token"
        )])));
        assert!(!super::claude_login_is_refreshable(&env(&[(
            "CLAUDE_CODE_OAUTH_TOKEN",
            "token"
        )])));

        let direct_plan = super::claude_account_plan_with_environment(
            None,
            None,
            Some(vec![(
                "ANTHROPIC_API_KEY".to_string(),
                "sk-test".to_string(),
            )]),
        );
        assert!(!super::claude_login_is_refreshable(
            &super::claude_child_environment_base(&direct_plan)
        ));

        let expired = super::ClaudeAssistantError {
            code: "authentication_failed".to_string(),
            message: "Claude is not authenticated. Run `claude auth login --claudeai`, then retry."
                .to_string(),
            http_status: Some(401),
        };
        assert!(super::can_retry_expired_login(Some(&expired), false, true));
        assert!(!super::can_retry_expired_login(Some(&expired), true, true));
        assert!(!super::can_retry_expired_login(Some(&expired), false, false));
        assert!(!super::can_retry_expired_login(None, false, true));
        let edge_blocked = super::ClaudeAssistantError {
            code: "edge_blocked".to_string(),
            message: "edge".to_string(),
            http_status: Some(403),
        };
        assert!(!super::can_retry_expired_login(
            Some(&edge_blocked),
            false,
            true
        ));
        let billing = super::ClaudeAssistantError {
            code: "billing_error".to_string(),
            message: "billing".to_string(),
            http_status: Some(401),
        };
        assert!(!super::can_retry_expired_login(Some(&billing), false, true));
    }

    #[test]
    fn claude_restart_errors_retire_process_while_edge_and_non_auth_failures_keep_session() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-process") else {
            eprintln!("skipping: python unavailable");
            return;
        };

        // An expired login refreshes once, then a second 401 publishes the
        // failed turn, retires the process, and the next message starts a
        // fresh CLI process.
        harness.create_thread("thread-auth");
        let auth_start = claude_test_log_lines(&harness.start_log);
        let auth_refresh_before = claude_test_log_lines(&harness.refresh_log);
        harness.start_turn("thread-auth", "turn-auth-fail", "authfail");
        assert_eq!(
            harness.wait_turn_state("thread-auth", "turn-auth-fail"),
            "error"
        );
        assert_eq!(
            claude_test_log_lines(&harness.refresh_log),
            auth_refresh_before + 1,
            "expired login refreshes exactly once per turn"
        );
        let auth_payload = claude_turn_completed_activity("thread-auth", "turn-auth-fail")
            .expect("auth turn.completed");
        assert_eq!(
            auth_payload["errorCode"],
            serde_json::json!("authentication_failed")
        );
        assert_eq!(auth_payload["httpStatus"], serde_json::json!(401));
        let auth_rows = claude_turn_activity_rows("thread-auth", "turn-auth-fail");
        let auth_errors: Vec<_> = auth_rows
            .iter()
            .filter(|row| row.kind == "runtime.error")
            .collect();
        assert_eq!(auth_errors.len(), 1, "second 401 publishes one runtime.error");
        assert_eq!(auth_errors[0].tone, "error");
        assert_eq!(auth_errors[0].summary, "Provider runtime error");
        assert_eq!(
            auth_errors[0].payload["errorCode"],
            serde_json::json!("authentication_failed")
        );
        assert_eq!(
            auth_errors[0].payload["class"],
            serde_json::json!("provider_error")
        );
        assert!(
            auth_errors[0].payload["message"]
                .as_str()
                .unwrap_or("")
                .contains("claude auth login")
        );
        assert_eq!(
            auth_rows
                .iter()
                .filter(|row| row.kind == "runtime.warning")
                .count(),
            0,
            "expired-login refresh retry is log-only upstream"
        );
        let auth_completed = auth_rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("auth turn.completed row");
        assert!(auth_errors[0].sequence < auth_completed.sequence);
        assert_eq!(claude_test_log_lines(&harness.start_log), auth_start + 1);
        harness.wait_exit_log_lines(1);
        assert!(
            !super::PARKED
                .lock()
                .unwrap()
                .contains_key("thread-auth"),
            "auth failure must not park the retired process"
        );
        harness.start_turn("thread-auth", "turn-auth-ok", "ok");
        assert_eq!(
            harness.wait_turn_state("thread-auth", "turn-auth-ok"),
            "completed"
        );
        assert_eq!(
            claude_test_log_lines(&harness.start_log),
            auth_start + 2,
            "next message after auth failure must spawn a fresh Claude process"
        );
        harness.wait_parked("thread-auth");

        // Non-auth failures keep the reusable live process parked and the next
        // message reuses it without spawning another process.
        harness.create_thread("thread-rate");
        let rate_start = claude_test_log_lines(&harness.start_log);
        harness.start_turn("thread-rate", "turn-rate-fail", "ratefail");
        assert_eq!(
            harness.wait_turn_state("thread-rate", "turn-rate-fail"),
            "error"
        );
        let rate_payload = claude_turn_completed_activity("thread-rate", "turn-rate-fail")
            .expect("rate turn.completed");
        let rate_rows = claude_turn_activity_rows("thread-rate", "turn-rate-fail");
        let rate_warnings: Vec<_> = rate_rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(rate_warnings.len(), 1);
        assert_eq!(rate_warnings[0].tone, "info");
        assert_eq!(rate_warnings[0].summary, "Runtime warning");
        assert_eq!(
            rate_warnings[0].payload["message"],
            serde_json::json!("Claude rate limit reached. Wait briefly, then retry.")
        );
        assert_eq!(rate_warnings[0].payload["detail"], rate_warnings[0].payload["message"]);
        assert_eq!(
            rate_warnings[0].payload["data"],
            serde_json::json!({"errorCode": "rate_limit"})
        );
        assert!(rate_warnings[0].payload.get("usageLimit").is_none());
        assert_eq!(
            rate_rows
                .iter()
                .filter(|row| row.kind == "runtime.error")
                .count(),
            0,
            "rate_limit terminal failures are warnings, not runtime errors"
        );
        let rate_completed = rate_rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("rate turn.completed row");
        assert!(rate_warnings[0].sequence < rate_completed.sequence);
        assert_eq!(
            rate_completed.payload["usageLimit"],
            serde_json::json!({"resetAt": null})
        );
        assert_eq!(rate_payload["errorCode"], serde_json::json!("rate_limit"));
        harness.wait_parked("thread-rate");
        assert_eq!(claude_test_log_lines(&harness.start_log), rate_start + 1);
        harness.start_turn("thread-rate", "turn-rate-ok", "ok");
        assert_eq!(
            harness.wait_turn_state("thread-rate", "turn-rate-ok"),
            "completed"
        );
        assert_eq!(
            claude_test_log_lines(&harness.start_log),
            rate_start + 1,
            "non-auth failure must reuse the parked Claude process"
        );
        harness.wait_parked("thread-rate");

        // An exhausted edge block also keeps the reusable live session.
        harness.create_thread("thread-edge");
        let edge_start = claude_test_log_lines(&harness.start_log);
        let edge_refresh_before = claude_test_log_lines(&harness.refresh_log);
        harness.start_turn("thread-edge", "turn-edge-fail", "edgeblock");
        assert_eq!(
            harness.wait_turn_state("thread-edge", "turn-edge-fail"),
            "error"
        );
        assert_eq!(
            claude_test_log_lines(&harness.refresh_log),
            edge_refresh_before,
            "edge block must not refresh the login"
        );
        let edge_payload = claude_turn_completed_activity("thread-edge", "turn-edge-fail")
            .expect("edge turn.completed");
        assert_eq!(
            edge_payload["errorCode"],
            serde_json::json!("edge_blocked")
        );
        let edge_rows = claude_turn_activity_rows("thread-edge", "turn-edge-fail");
        let edge_warnings: Vec<_> = edge_rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(edge_warnings.len(), 1);
        assert_eq!(
            edge_warnings[0].payload["message"],
            serde_json::json!("Request retry 1/1 in 0s (HTTP 403 Cloudflare block).")
        );
        assert_eq!(
            edge_warnings[0].payload["data"],
            serde_json::json!({"errorCode": "edge_blocked", "attempt": 1})
        );
        let edge_errors: Vec<_> = edge_rows
            .iter()
            .filter(|row| row.kind == "runtime.error")
            .collect();
        assert_eq!(edge_errors.len(), 1);
        assert_eq!(
            edge_errors[0].payload["errorCode"],
            serde_json::json!("edge_blocked")
        );
        assert_eq!(
            edge_errors[0].payload["class"],
            serde_json::json!("provider_error")
        );
        let edge_completed = edge_rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("edge turn.completed row");
        assert!(edge_warnings[0].sequence < edge_errors[0].sequence);
        assert!(edge_errors[0].sequence < edge_completed.sequence);
        harness.wait_parked("thread-edge");
        assert_eq!(claude_test_log_lines(&harness.start_log), edge_start + 1);
        harness.start_turn("thread-edge", "turn-edge-ok", "ok");
        assert_eq!(
            harness.wait_turn_state("thread-edge", "turn-edge-ok"),
            "completed"
        );
        assert_eq!(
            claude_test_log_lines(&harness.start_log),
            edge_start + 1,
            "edge block must reuse the parked Claude process"
        );
        harness.wait_parked("thread-edge");
    }

    #[test]
    fn claude_expired_login_refreshes_then_retries_same_process_once() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-auth-refresh") else {
            eprintln!("skipping: python unavailable");
            return;
        };

        // A refreshable stored login: 401 triggers `claude auth status`, then
        // the synthetic continuation prompt resumes the same live CLI.
        harness.create_thread("thread-refresh");
        let refresh_start = claude_test_log_lines(&harness.start_log);
        let refresh_before = claude_test_log_lines(&harness.refresh_log);
        harness.start_turn("thread-refresh", "turn-refresh", "refreshauth");
        assert_eq!(
            harness.wait_turn_state("thread-refresh", "turn-refresh"),
            "completed"
        );
        assert_eq!(
            claude_test_log_lines(&harness.refresh_log),
            refresh_before + 1,
            "expired login refreshes once before retrying"
        );
        assert_eq!(
            claude_test_log_lines(&harness.start_log),
            refresh_start + 1,
            "retry re-prompts the same live Claude process"
        );
        let refresh_rows = claude_turn_activity_rows("thread-refresh", "turn-refresh");
        assert_eq!(
            refresh_rows
                .iter()
                .filter(|row| row.kind == "runtime.warning" || row.kind == "runtime.error")
                .count(),
            0,
            "successful expired-login retry is log-only upstream"
        );
        let prompts = std::fs::read_to_string(&harness.prompt_log).unwrap_or_default();
        assert!(
            prompts
                .lines()
                .any(|line| line == super::CLAUDE_AUTH_REFRESH_CONTINUATION_PROMPT),
            "retry must send the upstream continuation prompt"
        );
        harness.wait_parked("thread-refresh");
        harness.start_turn("thread-refresh", "turn-refresh-next", "ok");
        assert_eq!(
            harness.wait_turn_state("thread-refresh", "turn-refresh-next"),
            "completed"
        );
        assert_eq!(
            claude_test_log_lines(&harness.start_log),
            refresh_start + 1,
            "refreshed session stays parked for the next message"
        );
        harness.wait_parked("thread-refresh");

        // A direct credential cannot be refreshed: the 401 fails the turn
        // without invoking `claude auth status` and retires the process.
        harness.create_thread("thread-direct");
        let direct_start = claude_test_log_lines(&harness.start_log);
        let direct_refresh_before = claude_test_log_lines(&harness.refresh_log);
        harness.start_turn_with_environment(
            "thread-direct",
            "turn-direct",
            "refreshauth",
            serde_json::json!({"ANTHROPIC_API_KEY": "sk-test"}),
        );
        assert_eq!(
            harness.wait_turn_state("thread-direct", "turn-direct"),
            "error"
        );
        assert_eq!(
            claude_test_log_lines(&harness.refresh_log),
            direct_refresh_before,
            "direct credentials must not trigger claude auth status"
        );
        let direct_payload = claude_turn_completed_activity("thread-direct", "turn-direct")
            .expect("direct credential turn.completed");
        assert_eq!(
            direct_payload["errorCode"],
            serde_json::json!("authentication_failed")
        );
        assert_eq!(direct_payload["httpStatus"], serde_json::json!(401));
        let direct_rows = claude_turn_activity_rows("thread-direct", "turn-direct");
        let direct_errors: Vec<_> = direct_rows
            .iter()
            .filter(|row| row.kind == "runtime.error")
            .collect();
        assert_eq!(direct_errors.len(), 1);
        assert_eq!(
            direct_errors[0].payload["errorCode"],
            serde_json::json!("authentication_failed")
        );
        assert_eq!(
            direct_rows
                .iter()
                .filter(|row| row.kind == "runtime.warning")
                .count(),
            0,
            "non-refreshable auth failure emits only its terminal runtime.error"
        );
        assert_eq!(claude_test_log_lines(&harness.start_log), direct_start + 1);
        harness.wait_exit_log_lines(1);
        assert!(
            !super::PARKED.lock().unwrap().contains_key("thread-direct"),
            "non-refreshable auth failure must retire the live process"
        );
    }

    #[test]
    fn claude_edge_block_retries_warn_each_attempt_and_emit_terminal_error() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-edge-warnings") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        unsafe {
            std::env::set_var("SYNARA_CLAUDE_EDGE_RETRY_DELAYS_MS", "5,5,5");
        }
        harness.create_thread("thread-edge-warn");
        harness.start_turn("thread-edge-warn", "turn-edge-warn", "edgeblock");
        assert_eq!(
            harness.wait_turn_state("thread-edge-warn", "turn-edge-warn"),
            "error"
        );
        let rows = claude_turn_activity_rows("thread-edge-warn", "turn-edge-warn");
        let warnings: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(warnings.len(), 3);
        let messages: Vec<&str> = warnings
            .iter()
            .map(|row| row.payload["message"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            messages,
            vec![
                "Request retry 1/3 in 1s (HTTP 403 Cloudflare block).",
                "Request retry 2/3 in 1s (HTTP 403 Cloudflare block).",
                "Request retry 3/3 in 1s (HTTP 403 Cloudflare block).",
            ]
        );
        for (index, warning) in warnings.iter().enumerate() {
            assert_eq!(warning.tone, "info");
            assert_eq!(warning.summary, "Runtime warning");
            assert_eq!(
                warning.payload["data"],
                serde_json::json!({
                    "errorCode": "edge_blocked",
                    "attempt": index + 1,
                })
            );
        }
        let errors: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "runtime.error")
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].tone, "error");
        assert_eq!(errors[0].summary, "Provider runtime error");
        assert_eq!(
            errors[0].payload["errorCode"],
            serde_json::json!("edge_blocked")
        );
        let completed = rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("edge turn.completed row");
        assert_eq!(completed.payload["state"], serde_json::json!("error"));
        assert_eq!(
            completed.payload["errorCode"],
            serde_json::json!("edge_blocked")
        );
        assert_eq!(completed.payload["httpStatus"], serde_json::json!(403));
        assert!(
            completed.payload["errorMessage"]
                .as_str()
                .unwrap_or("")
                .contains("still blocked after 3 automatic retries")
        );
        assert!(warnings[2].sequence < errors[0].sequence);
        assert!(errors[0].sequence < completed.sequence);
        harness.wait_parked("thread-edge-warn");
    }

    #[test]
    fn claude_api_retry_warnings_and_rate_limit_quota_evidence_ordering() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-runtime-events") else {
            eprintln!("skipping: python unavailable");
            return;
        };

        harness.create_thread("thread-retry");
        harness.start_turn("thread-retry", "turn-retry", "apiretry");
        assert_eq!(
            harness.wait_turn_state("thread-retry", "turn-retry"),
            "completed"
        );
        let retry_rows = claude_turn_activity_rows("thread-retry", "turn-retry");
        let retry_warnings: Vec<_> = retry_rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(retry_warnings.len(), 2);
        assert_eq!(retry_warnings[0].summary, "Provider retrying");
        assert_eq!(
            retry_warnings[0].payload["message"],
            serde_json::json!("Claude API error (HTTP 503), retrying.")
        );
        assert_eq!(retry_warnings[0].payload["willRetry"], serde_json::json!(true));
        assert_eq!(
            retry_warnings[0].payload["nativeEventType"],
            serde_json::json!("api_retry")
        );
        assert_eq!(retry_warnings[0].payload["data"]["attempt"], serde_json::json!(3));
        assert_eq!(
            retry_warnings[0].payload["data"]["error_status"],
            serde_json::json!(503)
        );
        assert_eq!(retry_warnings[1].summary, "Provider retrying");
        assert_eq!(
            retry_warnings[1].payload["message"],
            serde_json::json!("Claude API error (rate limited), retrying.")
        );
        assert_eq!(retry_warnings[1].payload["data"]["error"], serde_json::json!("rate_limit"));
        assert_eq!(retry_warnings[1].payload["data"]["attempt"], serde_json::json!(1));
        assert_eq!(
            retry_rows
                .iter()
                .filter(|row| row.kind == "runtime.error")
                .count(),
            0
        );
        let retry_completed = retry_rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("retry turn.completed row");
        assert_eq!(retry_completed.payload["state"], serde_json::json!("completed"));
        assert!(retry_completed.payload.get("usageLimit").is_none());
        harness.wait_parked("thread-retry");

        harness.create_thread("thread-quota");
        harness.start_turn("thread-quota", "turn-quota", "ratequota");
        assert_eq!(
            harness.wait_turn_state("thread-quota", "turn-quota"),
            "error"
        );
        let quota_rows = claude_turn_activity_rows("thread-quota", "turn-quota");
        let quota_warnings: Vec<_> = quota_rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(quota_warnings.len(), 1);
        assert_eq!(
            quota_warnings[0].payload["message"],
            serde_json::json!("Claude rate limit reached. Wait briefly, then retry.")
        );
        assert_eq!(
            quota_warnings[0].payload["data"],
            serde_json::json!({"errorCode": "rate_limit"})
        );
        assert!(quota_warnings[0].payload.get("usageLimit").is_none());
        assert_eq!(
            quota_rows
                .iter()
                .filter(|row| row.kind == "runtime.error")
                .count(),
            0
        );
        let quota_completed = quota_rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("quota turn.completed row");
        assert_eq!(
            quota_completed.payload["errorCode"],
            serde_json::json!("rate_limit")
        );
        let reset_at = quota_completed.payload["usageLimit"]["resetAt"]
            .as_str()
            .expect("completion retains quota reset evidence");
        assert!(!reset_at.is_empty());
        assert!(
            quota_rows
                .iter()
                .filter(|row| row.kind != "turn.completed")
                .all(|row| row.payload.get("usageLimit").is_none())
        );
        assert!(quota_warnings[0].sequence < quota_completed.sequence);
        harness.wait_parked("thread-quota");
    }

    #[test]
    fn claude_sdk_data_warnings_emit_in_order_and_filter_quiet() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-data-warnings") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-data-warn");
        harness.start_turn("thread-data-warn", "turn-data-warn", "datawarnings");
        assert_eq!(
            harness.wait_turn_state("thread-data-warn", "turn-data-warn"),
            "completed"
        );
        let rows = claude_turn_activity_rows("thread-data-warn", "turn-data-warn");
        let warnings: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        let messages: Vec<&str> = warnings
            .iter()
            .map(|row| row.payload["message"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            messages,
            vec![
                "Claude could not sync part of this session's transcript.",
                "Some Claude instructions exceeded the size limit.",
                "Claude reported that some session data could not be saved.",
                "Claude reported that some file attachments are missing.",
            ]
        );
        for warning in &warnings {
            assert_eq!(warning.tone, "info");
            assert_eq!(warning.summary, "Runtime warning");
            assert_eq!(warning.payload["detail"], warning.payload["message"]);
            assert!(warning.payload.get("data").is_none());
            assert!(warning.payload.get("nativeEventType").is_none());
        }
        let completed = rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("turn.completed row");
        assert!(
            warnings
                .iter()
                .all(|warning| warning.sequence < completed.sequence)
        );
        harness.wait_parked("thread-data-warn");
    }

    #[test]
    fn claude_stream_tool_deltas_feed_ownership_and_matching() {
        let mut state = super::ClaudeTaskState::default();
        let outer = super::ClaudeSubagentRun {
            tool_use_id: "toolu_outer".to_string(),
            task_id: Some("task-outer".to_string()),
            child_thread_id: "child-outer".to_string(),
            child_message_id: "child-msg".to_string(),
            owner_tool_use_id: None,
            background: false,
            title: Some("Outer worker".to_string()),
        };
        state
            .run_history
            .insert("toolu_outer".to_string(), outer.clone());
        state.runs.insert("toolu_outer".to_string(), outer);
        let mut pending_tools = std::collections::HashMap::new();
        let mut streaming_tools = std::collections::HashMap::new();
        let mut todo_input_fingerprints = std::collections::HashMap::new();
        let frame = serde_json::json!({
            "type": "stream_event",
            "parent_tool_use_id": "toolu_outer",
        });
        let block = serde_json::json!({
            "type": "tool_use", "id": "toolu_bg", "name": "Bash", "input": {},
        });
        let (index, tool) = super::claude_track_streamed_tool_start(
            &mut state,
            &mut pending_tools,
            "root-thread",
            &frame,
            0,
            &block,
        )
        .expect("streamed tool use");
        assert_eq!(index, ("toolu_outer".to_string(), 0));
        streaming_tools.insert(index, tool);
        assert_eq!(
            state.tool_owners.get("toolu_bg").map(String::as_str),
            Some("toolu_outer")
        );
        assert!(
            !super::claude_apply_streamed_tool_delta(
                &mut streaming_tools,
                &mut state,
                &mut pending_tools,
                &mut todo_input_fingerprints,
                "root-thread",
                &frame,
                &serde_json::json!({
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": r#"{"command":"sleep 3"#},
                }),
            )
            .parsed
        );
        assert!(
            super::claude_apply_streamed_tool_delta(
                &mut streaming_tools,
                &mut state,
                &mut pending_tools,
                &mut todo_input_fingerprints,
                "root-thread",
                &frame,
                &serde_json::json!({
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": r#"","description":"Sleep briefly"}"#,
                    },
                }),
            )
            .parsed
        );
        assert_eq!(
            pending_tools["toolu_bg"].1["description"],
            serde_json::json!("Sleep briefly")
        );
        let by_description = serde_json::json!({
            "task_id": "bash-bg", "task_type": "local_bash",
            "description": "Sleep briefly",
        });
        assert_eq!(
            super::claude_resolve_background_task_owner(&state, &pending_tools, &by_description),
            super::ClaudeTaskTarget::Subagent("toolu_outer".to_string())
        );
        let by_command = serde_json::json!({
            "task_id": "bash-bg", "task_type": "local_bash",
            "description": "sleep 3",
        });
        assert_eq!(
            super::claude_resolve_background_task_owner(&state, &pending_tools, &by_command),
            super::ClaudeTaskTarget::Subagent("toolu_outer".to_string())
        );
    }

    #[test]
    fn claude_streamed_todowrite_deltas_dedupe_by_input_fingerprint() {
        let mut state = super::ClaudeTaskState::default();
        let mut pending_tools = std::collections::HashMap::new();
        let mut streaming_tools = std::collections::HashMap::new();
        let mut fingerprints = std::collections::HashMap::new();
        let frame = serde_json::json!({"type": "stream_event"});
        let block = serde_json::json!({
            "type": "tool_use", "id": "toolu_todo", "name": "TodoWrite", "input": {},
        });
        let (index, tool) = super::claude_track_streamed_tool_start(
            &mut state,
            &mut pending_tools,
            "root-thread",
            &frame,
            1,
            &block,
        )
        .expect("streamed TodoWrite");
        assert!(super::claude_todo_tasks_update(
            &tool.tool_use_id,
            &tool.tool_name,
            &tool.input,
            &mut fingerprints,
        )
        .is_none());
        streaming_tools.insert(index, tool);

        let incomplete = super::claude_apply_streamed_tool_delta(
            &mut streaming_tools,
            &mut state,
            &mut pending_tools,
            &mut fingerprints,
            "root-thread",
            &frame,
            &serde_json::json!({
                "index": 1,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": r#"{"todos":[{"content":"port","status":"in_progress","activeForm":"Porting"}"#,
                },
            }),
        );
        assert!(!incomplete.parsed);
        assert!(incomplete.todo_payload.is_none());

        let complete = super::claude_apply_streamed_tool_delta(
            &mut streaming_tools,
            &mut state,
            &mut pending_tools,
            &mut fingerprints,
            "root-thread",
            &frame,
            &serde_json::json!({
                "index": 1,
                "delta": {"type": "input_json_delta", "partial_json": r#"]}"#},
            }),
        );
        assert!(complete.parsed);
        assert_eq!(
            complete.todo_payload.expect("streamed task payload"),
            serde_json::json!({"tasks": [{"task": "Porting", "status": "inProgress"}]})
        );

        let duplicate_delta = super::claude_apply_streamed_tool_delta(
            &mut streaming_tools,
            &mut state,
            &mut pending_tools,
            &mut fingerprints,
            "root-thread",
            &frame,
            &serde_json::json!({
                "index": 1,
                "delta": {"type": "input_json_delta", "partial_json": "\n"},
            }),
        );
        assert!(duplicate_delta.parsed);
        assert!(duplicate_delta.todo_payload.is_none());

        let complete_frame_input = serde_json::json!({
            "todos": [{"content": "port", "status": "in_progress", "activeForm": "Porting"}],
        });
        assert!(super::claude_todo_tasks_update(
            "toolu_todo",
            "TodoWrite",
            &complete_frame_input,
            &mut fingerprints,
        )
        .is_none());
        assert_eq!(
            super::claude_todo_tasks_update(
                "toolu_todo_plain",
                "TodoWrite",
                &complete_frame_input,
                &mut fingerprints,
            ),
            Some(serde_json::json!({"tasks": [{"task": "Porting", "status": "inProgress"}]}))
        );
        assert_eq!(
            pending_tools["toolu_todo"].1["todos"][0]["content"],
            serde_json::json!("port")
        );
    }

    #[test]
    fn claude_streamed_tool_use_tracks_ownership_before_assistant_frames() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-stream-task-ownership") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-stream-owner");
        harness.start_turn(
            "thread-stream-owner",
            "turn-stream-owner",
            "streamtaskownership",
        );
        assert_eq!(
            harness.wait_turn_state("thread-stream-owner", "turn-stream-owner"),
            "completed"
        );
        let root_rows = claude_turn_activity_rows("thread-stream-owner", "turn-stream-owner");
        let started = root_rows
            .iter()
            .find(|row| row.kind == "task.started")
            .expect("root task.started");
        assert_eq!(started.summary, "local_agent task started");
        assert_eq!(
            started.payload["taskId"],
            serde_json::json!("stream-task-outer")
        );
        assert_eq!(
            started.payload["toolUseId"],
            serde_json::json!("toolu_stream_outer")
        );
        assert_eq!(
            started.payload["detail"],
            serde_json::json!("Stream outer")
        );
        let child_tid: String = {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.query_row(
                "SELECT thread_id FROM projection_threads \
                 WHERE parent_thread_id = 'thread-stream-owner' AND title = 'Stream outer'",
                [],
                |row| row.get(0),
            )
            .expect("child thread launched from streamed Task tool use")
        };
        let child_rows = claude_thread_activity_rows(&child_tid);
        let child_started = child_rows
            .iter()
            .find(|row| row.kind == "task.started")
            .expect("child task.started");
        assert_eq!(
            child_started.payload["taskId"],
            serde_json::json!("stream-bash-bg")
        );
        assert_eq!(
            child_started.payload["toolUseId"],
            serde_json::json!("toolu_stream_bash")
        );
        let child_warnings: Vec<_> = child_rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(child_warnings.len(), 1);
        assert_eq!(
            child_warnings[0].payload["message"],
            serde_json::json!("Stream bash job")
        );
        assert_eq!(child_warnings[0].summary, "Moved to background");
        assert!(root_rows
            .iter()
            .all(|row| row.payload["taskId"] != serde_json::json!("stream-bash-bg")));
        harness.wait_parked("thread-stream-owner");
    }

    #[test]
    fn claude_streamed_todo_write_emits_task_updates_without_assistant_duplicate() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-stream-todo-write") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-stream-todo");
        harness.start_turn(
            "thread-stream-todo",
            "turn-stream-todo",
            "streamtodowrite",
        );
        assert_eq!(
            harness.wait_turn_state("thread-stream-todo", "turn-stream-todo"),
            "completed"
        );
        let rows = claude_turn_activity_rows("thread-stream-todo", "turn-stream-todo");
        let updates: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "turn.tasks.updated")
            .collect();
        assert_eq!(
            updates.len(),
            2,
            "the streamed TodoWrite must emit once and the complete assistant frame must not duplicate it"
        );
        assert_eq!(updates[0].summary, "Task list updated");
        assert_eq!(
            updates[0].payload,
            serde_json::json!({"tasks": [
                {"task": "first", "status": "pending"},
                {"task": "Seconding", "status": "inProgress"},
            ]})
        );
        assert_eq!(
            updates[1].payload,
            serde_json::json!({"tasks": [
                {"task": "plain frame task", "status": "completed"},
            ]})
        );
        harness.wait_parked("thread-stream-todo");
    }

    #[test]
    fn claude_tool_output_buffering_projects_raw_output_into_completion_data() {
        assert_eq!(
            super::claude_tool_result_stream_kind("command_execution"),
            Some("command_output")
        );
        assert_eq!(
            super::claude_tool_result_stream_kind("file_change"),
            Some("file_change_output")
        );
        assert_eq!(
            super::claude_tool_result_stream_kind("dynamic_tool_call"),
            None
        );

        let bash_block = serde_json::json!({
            "type": "tool_result",
            "tool_use_id": "toolu_1",
            "content": "hello",
        });
        let buffered = super::claude_buffered_tool_output_from_result(
            "command_execution",
            &bash_block,
        )
        .expect("command output buffered");
        assert_eq!(buffered.text, "hello");
        assert!(!buffered.truncated);
        assert!(
            super::claude_buffered_tool_output_from_result("dynamic_tool_call", &bash_block)
                .is_none()
        );
        assert!(super::claude_buffered_tool_output_from_result(
            "command_execution",
            &serde_json::json!({"content": ""}),
        )
        .is_none());

        let array_block = serde_json::json!({
            "content": [
                {"type": "text", "text": "first\n"},
                {"type": "text", "text": "second"},
            ],
        });
        let buffered_array = super::claude_buffered_tool_output_from_result(
            "file_change",
            &array_block,
        )
        .expect("file change output buffered");
        assert_eq!(buffered_array.text, "first\nsecond");
        assert!(!buffered_array.truncated);

        let first = super::claude_buffered_tool_output_from_result(
            "command_execution",
            &serde_json::json!({"content": "first line\n"}),
        )
        .expect("first delta");
        let second = super::claude_append_buffered_tool_output(&first, "second line\n");
        assert_eq!(second.text, "first line\nsecond line\n");
        assert!(!second.truncated);

        let marker = super::CLAUDE_BUFFERED_TEXT_TRUNCATION_MARKER;
        let limit = super::CLAUDE_MAX_BUFFERED_TOOL_OUTPUT_CHARS;
        let exactly = "a".repeat(limit);
        let exact_buffered = super::claude_buffered_tool_output_from_result(
            "command_execution",
            &serde_json::json!({"content": exactly}),
        )
        .expect("exact limit output");
        assert_eq!(exact_buffered.text, exactly);
        assert!(!exact_buffered.truncated);

        let overflow_text = format!("{}{}", "a".repeat(limit), "tail");
        let overflow = super::claude_buffered_tool_output_from_result(
            "command_execution",
            &serde_json::json!({"content": overflow_text}),
        )
        .expect("overflow output");
        assert_eq!(
            overflow.text,
            format!("{}{}", "a".repeat(limit - marker.len()), marker)
        );
        assert!(overflow.truncated);
        assert_eq!(overflow.text.encode_utf16().count(), limit);
        assert_eq!(
            super::claude_append_capped_buffered_text("", "abcdef", 5),
            &marker[..5]
        );
        assert_eq!(super::claude_append_capped_buffered_text("", "abcdef", 0), "");

        let data = serde_json::json!({
            "toolCallId": "toolu_1",
            "result": {"content": "hello"},
        });
        let merged =
            super::claude_merge_buffered_tool_output_data(data.clone(), &buffered);
        assert_eq!(
            merged.get("rawOutput"),
            Some(&serde_json::json!({"output": "hello"}))
        );
        assert_eq!(merged["toolCallId"], serde_json::json!("toolu_1"));
        assert_eq!(merged["result"], data["result"]);

        let empty_structured = serde_json::json!({
            "rawOutput": {"stdout": "", "stderr": ""},
        });
        let merged = super::claude_merge_buffered_tool_output_data(
            empty_structured,
            &buffered,
        );
        assert_eq!(
            merged["rawOutput"],
            serde_json::json!({"stdout": "", "stderr": "", "output": "hello"})
        );

        let structured = serde_json::json!({
            "rawOutput": {"stdout": "provider output", "stderr": ""},
        });
        let merged =
            super::claude_merge_buffered_tool_output_data(structured, &buffered);
        assert_eq!(
            merged["rawOutput"],
            serde_json::json!({"stdout": "provider output", "stderr": ""})
        );

        let string_output = serde_json::json!({"rawOutput": "provider output"});
        let merged =
            super::claude_merge_buffered_tool_output_data(string_output, &buffered);
        assert_eq!(
            merged["rawOutput"],
            serde_json::json!({"output": "provider output"})
        );
        let blank_output = serde_json::json!({"rawOutput": "  "});
        let merged =
            super::claude_merge_buffered_tool_output_data(blank_output, &buffered);
        assert_eq!(
            merged["rawOutput"],
            serde_json::json!({"output": "hello"})
        );

        let truncated = super::ClaudeBufferedToolOutput {
            text: "capped".to_string(),
            truncated: true,
        };
        let provider_output = serde_json::json!({"rawOutput": {"output": "provider"}});
        let merged = super::claude_merge_buffered_tool_output_data(
            provider_output,
            &truncated,
        );
        assert_eq!(
            merged["rawOutput"],
            serde_json::json!({"output": "provider", "truncated": true})
        );
        let scalar = super::claude_merge_buffered_tool_output_data(
            serde_json::json!("scalar"),
            &buffered,
        );
        assert_eq!(
            scalar,
            serde_json::json!({"rawOutput": {"output": "hello"}})
        );
    }

    #[test]
    fn claude_approval_classification_detail_and_tool_call_id_match_upstream() {
        assert_eq!(
            super::claude_permission_request_type("Bash"),
            "command_execution_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("Read"),
            "file_read_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("Grep"),
            "file_read_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("Edit"),
            "file_change_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("NotebookEdit"),
            "file_change_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("Agent"),
            "tool_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("mcp__github__create_issue"),
            "tool_approval"
        );
        assert_eq!(
            super::claude_permission_request_type("run_command"),
            "command_execution_approval"
        );
        assert_eq!(super::claude_permission_kind("Read"), "file-read");
        assert_eq!(super::claude_permission_kind("Edit"), "file-change");
        assert_eq!(
            super::claude_permission_tool_call_id(
                &serde_json::json!({"tool_use_id": " toolu_1 "})
            ),
            Some("toolu_1".to_string())
        );
        let detail = super::claude_approval_request_detail(
            "mcp__github__create_issue",
            &serde_json::json!({"repo": "synara", "token": "ghp_live_secret"}),
        );
        assert!(detail.contains("[redacted]"));
        assert!(!detail.contains("ghp_live_secret"));
    }

    #[test]
    fn claude_streamed_tool_items_classify_details_and_dedupe_updates() {
        assert_eq!(super::claude_tool_item_type("Bash"), "command_execution");
        assert_eq!(super::claude_tool_item_type("Write"), "file_change");
        assert_eq!(super::claude_tool_item_type("Task"), "collab_agent_tool_call");
        assert_eq!(super::claude_tool_item_type("Grep"), "dynamic_tool_call");
        assert_eq!(super::claude_tool_item_type("WebSearch"), "web_search");
        assert_eq!(super::claude_tool_item_type("image_gen"), "image_generation");
        assert_eq!(super::claude_tool_item_type("mcp__server__tool"), "mcp_tool_call");
        assert_eq!(
            super::claude_tool_item_type("mcp__synara__synara_update_plan"),
            "plan"
        );
        assert_eq!(super::claude_tool_item_type("TodoWrite"), "plan");
        assert_eq!(
            super::claude_tool_request_detail("Bash", &serde_json::json!({"command": "echo hi"})),
            "Bash: echo hi"
        );
        assert_eq!(
            super::claude_tool_request_detail("Bash", &serde_json::json!({"cmd": " pwd "})),
            "Bash: pwd"
        );
        assert_eq!(
            super::claude_tool_request_detail(
                "Bash",
                &serde_json::json!({"command": "x".repeat(500)})
            ),
            format!("Bash: {}", "x".repeat(400))
        );
        let serialized = format!("{{\"file_path\":\"{}\"}}", "a".repeat(500));
        assert_eq!(
            super::claude_tool_request_detail("Read", &serde_json::json!({"file_path": "a".repeat(500)})),
            format!("Read: {}...", &serialized[..397])
        );

        let mut state = super::ClaudeTaskState::default();
        let mut pending_tools = std::collections::HashMap::new();
        let mut streaming_tools = std::collections::HashMap::new();
        let mut fingerprints = std::collections::HashMap::new();
        let frame = serde_json::json!({"type": "stream_event"});
        let block = serde_json::json!({
            "type": "tool_use", "id": "toolu_stream_bash", "name": "Bash", "input": {},
        });
        let (index, tool) = super::claude_track_streamed_tool_start(
            &mut state,
            &mut pending_tools,
            "root-thread",
            &frame,
            0,
            &block,
        )
        .expect("streamed tool use");
        assert_eq!(tool.item_type, "command_execution");
        assert_eq!(tool.title, "Command run");
        assert_eq!(tool.detail, "Bash: {}");
        streaming_tools.insert(index, tool);

        let incomplete = super::claude_apply_streamed_tool_delta(
            &mut streaming_tools,
            &mut state,
            &mut pending_tools,
            &mut fingerprints,
            "root-thread",
            &frame,
            &serde_json::json!({
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": r#"{"command":"echo"#},
            }),
        );
        assert!(!incomplete.parsed);
        assert!(incomplete.item_updated.is_none());

        let complete = super::claude_apply_streamed_tool_delta(
            &mut streaming_tools,
            &mut state,
            &mut pending_tools,
            &mut fingerprints,
            "root-thread",
            &frame,
            &serde_json::json!({
                "index": 0,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": r#" hi","description":"Print hi"}"#,
                },
            }),
        );
        assert!(complete.parsed);
        let (key, updated) = complete.item_updated.expect("tool.updated candidate");
        assert_eq!(key, (String::new(), 0));
        assert_eq!(updated.detail, "Bash: echo hi");
        assert_eq!(updated.input["description"], serde_json::json!("Print hi"));

        let duplicate = super::claude_apply_streamed_tool_delta(
            &mut streaming_tools,
            &mut state,
            &mut pending_tools,
            &mut fingerprints,
            "root-thread",
            &frame,
            &serde_json::json!({
                "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "\n"},
            }),
        );
        assert!(duplicate.parsed);
        assert!(duplicate.item_updated.is_none());

        let (removed_key, removed) =
            super::claude_take_in_flight_tool(&mut streaming_tools, "toolu_stream_bash")
                .expect("matching tool result removes the in-flight tool");
        assert_eq!(removed_key, (String::new(), 0));
        assert_eq!(removed.tool_use_id, "toolu_stream_bash");
        assert!(
            super::claude_take_in_flight_tool(&mut streaming_tools, "toolu_stream_bash").is_none()
        );
    }

    #[test]
    fn claude_complete_frame_tool_open_dedupes_and_skips_main_thread() {
        let mut state = super::ClaudeTaskState::default();
        state.run_history.insert(
            "toolu_outer".to_string(),
            super::ClaudeSubagentRun {
                tool_use_id: "toolu_outer".to_string(),
                task_id: Some("task-outer".to_string()),
                child_thread_id: "child-outer".to_string(),
                child_message_id: "child-msg".to_string(),
                owner_tool_use_id: None,
                background: true,
                title: Some("Outer worker".to_string()),
            },
        );
        let mut streaming_tools = std::collections::HashMap::new();
        let block = serde_json::json!({
            "type": "tool_use", "id": "toolu_child_bash", "name": "Bash", "input": {},
        });
        assert!(super::claude_track_complete_frame_tool(
            &mut state,
            &mut streaming_tools,
            &serde_json::json!({"type": "assistant"}),
            &block,
        )
        .is_none());

        let sub_frame = serde_json::json!({
            "type": "assistant", "parent_tool_use_id": "toolu_outer",
        });
        let (key, tool) = super::claude_track_complete_frame_tool(
            &mut state,
            &mut streaming_tools,
            &sub_frame,
            &block,
        )
        .expect("subagent complete-frame tool opens an in-flight item");
        assert_eq!(key, ("toolu_outer".to_string(), -1));
        assert_eq!(tool.item_type, "command_execution");
        assert_eq!(tool.detail, "Bash: {}");
        assert_eq!(
            state.tool_owners.get("toolu_child_bash").map(String::as_str),
            Some("toolu_outer")
        );
        assert!(
            super::claude_track_complete_frame_tool(
                &mut state,
                &mut streaming_tools,
                &sub_frame,
                &block,
            )
            .is_none(),
            "already-open tool-use id must not duplicate the complete-frame item"
        );

        let next_block = serde_json::json!({
            "type": "tool_use", "id": "toolu_child_read", "name": "Read", "input": {},
        });
        let (next_key, _) =
            super::claude_track_complete_frame_tool(&mut state, &mut streaming_tools, &sub_frame, &next_block)
                .expect("second synthetic key");
        assert_eq!(next_key, ("toolu_outer".to_string(), -2));
        assert!(super::claude_track_complete_frame_tool(
            &mut state,
            &mut streaming_tools,
            &sub_frame,
            &serde_json::json!({
                "type": "tool_use", "id": "toolu_ask", "name": "AskUserQuestion", "input": {},
            }),
        )
        .is_none());
        assert!(super::claude_track_complete_frame_tool(
            &mut state,
            &mut streaming_tools,
            &sub_frame,
            &serde_json::json!({"type": "text", "text": "not a tool"}),
        )
        .is_none());
    }

    #[test]
    fn claude_streamed_tool_items_follow_start_update_result_and_turn_end_lifecycle() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-stream-tool-items") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-stream-tool-items");
        harness.start_turn(
            "thread-stream-tool-items",
            "turn-stream-tool-items",
            "streamtoolitems",
        );
        assert_eq!(
            harness.wait_turn_state("thread-stream-tool-items", "turn-stream-tool-items"),
            "completed"
        );
        let rows =
            claude_turn_activity_rows("thread-stream-tool-items", "turn-stream-tool-items");
        let tool_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.kind.starts_with("tool."))
            .collect();
        assert_eq!(
            tool_rows.len(),
            7,
            "two started, two input updates, one result update, and two completions"
        );
        assert!(tool_rows.iter().all(|row| row.tone == "tool"));

        let tool_starts = |tool_call_id: &str| -> Vec<_> {
            tool_rows
                .iter()
                .filter(|row| {
                    row.kind == "tool.started"
                        && row.payload["data"]["toolCallId"] == serde_json::json!(tool_call_id)
                })
                .collect()
        };
        let bash_started = tool_starts("toolu_stream_bash");
        assert_eq!(
            bash_started.len(),
            1,
            "complete assistant frame must not duplicate a streamed tool item"
        );
        assert_eq!(bash_started[0].summary, "Command run started");
        assert_eq!(
            bash_started[0].payload["itemType"],
            serde_json::json!("command_execution")
        );
        assert_eq!(
            bash_started[0].payload["status"],
            serde_json::json!("inProgress")
        );
        assert_eq!(
            bash_started[0].payload["title"],
            serde_json::json!("Command run")
        );
        assert_eq!(bash_started[0].payload["detail"], serde_json::json!("Bash: {}"));
        assert_eq!(
            bash_started[0].payload["data"]["callId"],
            serde_json::json!("toolu_stream_bash")
        );
        assert_eq!(
            bash_started[0].payload["data"]["toolName"],
            serde_json::json!("Bash")
        );
        assert_eq!(bash_started[0].payload["data"]["input"], serde_json::json!({}));

        let bash_updates: Vec<_> = tool_rows
            .iter()
            .filter(|row| {
                row.kind == "tool.updated"
                    && row.payload["data"]["toolCallId"] == serde_json::json!("toolu_stream_bash")
            })
            .collect();
        assert_eq!(bash_updates.len(), 2);
        assert_eq!(bash_updates[0].payload["detail"], serde_json::json!("Bash: echo hi"));
        assert_eq!(
            bash_updates[0].payload["status"],
            serde_json::json!("inProgress")
        );
        assert_eq!(
            bash_updates[0].payload["data"]["input"],
            serde_json::json!({"command": "echo hi", "description": "Print hi"})
        );
        assert_eq!(bash_updates[1].payload["detail"], serde_json::json!("Bash: echo hi"));
        assert_eq!(
            bash_updates[1].payload["data"]["result"]["tool_use_id"],
            serde_json::json!("toolu_stream_bash")
        );
        assert_eq!(
            bash_updates[1].payload["data"]["result"]["content"],
            serde_json::json!("hi")
        );
        assert!(
            bash_updates[1].payload["data"].get("rawOutput").is_none(),
            "result update must not attach buffered output before completion"
        );

        let bash_completed: Vec<_> = tool_rows
            .iter()
            .filter(|row| {
                row.kind == "tool.completed"
                    && row.payload["data"]["toolCallId"] == serde_json::json!("toolu_stream_bash")
            })
            .collect();
        assert_eq!(
            bash_completed.len(),
            1,
            "duplicate tool_result must not emit duplicate completion"
        );
        assert_eq!(bash_completed[0].summary, "Command run");
        assert_eq!(
            bash_completed[0].payload["status"],
            serde_json::json!("completed")
        );
        assert_eq!(
            bash_completed[0].payload["data"]["result"]["content"],
            serde_json::json!("hi")
        );
        assert_eq!(
            bash_completed[0].payload["data"]["rawOutput"],
            serde_json::json!({"output": "hi"})
        );

        let read_started = tool_starts("toolu_stream_read");
        assert_eq!(read_started.len(), 1);
        assert_eq!(read_started[0].summary, "Tool call started");
        assert_eq!(
            read_started[0].payload["itemType"],
            serde_json::json!("dynamic_tool_call")
        );
        assert_eq!(
            read_started[0].payload["title"],
            serde_json::json!("Tool call")
        );
        assert_eq!(
            read_started[0].payload["detail"],
            serde_json::json!("Read: {}")
        );
        let read_update = tool_rows
            .iter()
            .find(|row| {
                row.kind == "tool.updated"
                    && row.payload["data"]["toolCallId"] == serde_json::json!("toolu_stream_read")
            })
            .expect("read input update");
        assert_eq!(
            read_update.payload["detail"],
            serde_json::json!("Read: {\"file_path\":\"C:/tmp/x.txt\"}")
        );
        let read_completed = tool_rows
            .iter()
            .find(|row| {
                row.kind == "tool.completed"
                    && row.payload["data"]["toolCallId"] == serde_json::json!("toolu_stream_read")
            })
            .expect("in-flight tool completes at turn end");
        assert_eq!(
            read_completed.payload["status"],
            serde_json::json!("completed")
        );
        assert!(read_completed.sequence > bash_completed[0].sequence);
        assert!(read_completed.payload["data"].get("result").is_none());
        harness.wait_parked("thread-stream-tool-items");
    }

    #[test]
    fn claude_streamed_tool_output_projects_raw_output_only_on_completion() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-stream-tool-output") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-stream-output");
        harness.start_turn(
            "thread-stream-output",
            "turn-stream-output",
            "streamtooloutput",
        );
        assert_eq!(
            harness.wait_turn_state("thread-stream-output", "turn-stream-output"),
            "completed"
        );
        let rows = claude_turn_activity_rows("thread-stream-output", "turn-stream-output");
        let tool_rows: Vec<_> = rows
            .iter()
            .filter(|row| row.kind.starts_with("tool."))
            .collect();
        let rows_for = |tool_call_id: &str, kind: &str| -> Vec<_> {
            tool_rows
                .iter()
                .filter(|row| {
                    row.kind == kind
                        && row.payload["data"]["toolCallId"] == serde_json::json!(tool_call_id)
                })
                .collect()
        };

        let bash_updates = rows_for("toolu_output_bash", "tool.updated");
        assert_eq!(bash_updates.len(), 1);
        assert_eq!(
            bash_updates[0].payload["data"]["result"]["content"],
            serde_json::json!("command output")
        );
        assert!(bash_updates[0].payload["data"].get("rawOutput").is_none());
        let bash_completed = rows_for("toolu_output_bash", "tool.completed");
        assert_eq!(bash_completed.len(), 1);
        assert_eq!(
            bash_completed[0].payload["data"]["rawOutput"],
            serde_json::json!({"output": "command output"})
        );
        assert_eq!(
            bash_completed[0].payload["data"]["result"]["content"],
            serde_json::json!("command output")
        );

        let write_updates = rows_for("toolu_output_write", "tool.updated");
        assert_eq!(write_updates.len(), 1);
        assert!(write_updates[0].payload["data"].get("rawOutput").is_none());
        let write_completed = rows_for("toolu_output_write", "tool.completed");
        assert_eq!(write_completed.len(), 1);
        assert_eq!(write_completed[0].payload["itemType"], "file_change");
        let write_content = write_completed[0].payload["data"]["result"]["content"]
            .as_str()
            .expect("write result content");
        assert_eq!(write_content.encode_utf16().count(), 2_000);
        assert!(write_content.ends_with("... [truncated]"));
        assert_eq!(
            write_completed[0].payload["data"]["rawOutput"]["truncated"],
            serde_json::json!(true)
        );
        assert_eq!(
            write_completed[0].payload["data"]["__synaraTruncated"],
            serde_json::json!(true)
        );
        let write_output = write_completed[0].payload["data"]["rawOutput"]["output"]
            .as_str()
            .expect("write raw output");
        assert_eq!(write_output.encode_utf16().count(), 2_000);
        assert!(write_output.ends_with("... [truncated]"));
        assert_eq!(
            write_output,
            format!(
                "{}... [truncated]",
                "x".repeat(2_000 - "... [truncated]".len())
            )
        );
        assert_eq!(
            tool_rows
                .iter()
                .filter(|row| row.kind == "tool.started")
                .count(),
            2
        );
        harness.wait_parked("thread-stream-output");
    }

    #[test]
    fn claude_task_owner_resolution_routes_nested_and_background_work() {
        let run = |tool_use_id: &str,
                   task_id: Option<&str>,
                   child_thread_id: &str,
                   owner_tool_use_id: Option<&str>,
                   title: &str| super::ClaudeSubagentRun {
            tool_use_id: tool_use_id.to_string(),
            task_id: task_id.map(str::to_string),
            child_thread_id: child_thread_id.to_string(),
            child_message_id: "child-msg".to_string(),
            owner_tool_use_id: owner_tool_use_id.map(str::to_string),
            background: false,
            title: Some(title.to_string()),
        };
        let mut state = super::ClaudeTaskState::default();
        let outer = run(
            "toolu_outer",
            Some("task-outer"),
            "child-outer",
            None,
            "Outer worker",
        );
        let inner = run(
            "toolu_inner",
            Some("task-inner"),
            "child-inner",
            Some("toolu_outer"),
            "Inner worker",
        );
        state.runs.insert("toolu_outer".to_string(), outer.clone());
        state.runs.insert("toolu_inner".to_string(), inner.clone());
        state
            .run_history
            .insert("toolu_outer".to_string(), outer.clone());
        state
            .run_history
            .insert("toolu_inner".to_string(), inner.clone());
        state
            .tool_use_id_by_task_id
            .insert("task-outer".to_string(), "toolu_outer".to_string());
        state
            .tool_use_id_by_task_id
            .insert("task-inner".to_string(), "toolu_inner".to_string());
        state
            .tool_use_id_aliases
            .insert("toolu_resume".to_string(), "toolu_inner".to_string());
        state
            .tool_owners
            .insert("toolu_outer_bash".to_string(), "toolu_outer".to_string());
        assert_eq!(
            super::claude_resolve_subagent_tool_use_id(&state, "toolu_resume"),
            "toolu_inner"
        );
        // A subagent's own task reports to its launcher context.
        let (target, run) = super::claude_resolve_task_event_owner(&state, "task-inner", None);
        assert_eq!(target, super::ClaudeTaskTarget::Subagent("toolu_outer".to_string()));
        assert_eq!(run.expect("inner run").tool_use_id, "toolu_inner");
        let (target, run) = super::claude_resolve_task_event_owner(&state, "task-outer", None);
        assert_eq!(target, super::ClaudeTaskTarget::Root);
        assert!(run.is_some());

        let mut pending_tools = std::collections::HashMap::new();
        pending_tools.insert(
            "toolu_outer_bash".to_string(),
            (
                "Bash".to_string(),
                serde_json::json!({
                    "command": "sleep 3 && echo bg",
                    "description": "Sleep briefly then echo bg",
                }),
            ),
        );
        pending_tools.insert(
            "toolu_root_bash".to_string(),
            (
                "Bash".to_string(),
                serde_json::json!({"description": "root job"}),
            ),
        );
        let resolve = |task: serde_json::Value| {
            super::claude_resolve_background_task_owner(&state, &pending_tools, &task)
        };
        // Description match routes a subagent's background Bash to its child.
        assert_eq!(
            resolve(serde_json::json!({
                "task_id": "bash-bg",
                "task_type": "local_bash",
                "description": "Sleep briefly then echo bg",
            })),
            super::ClaudeTaskTarget::Subagent("toolu_outer".to_string())
        );
        // Raw command fallback matches the same in-flight tool.
        assert_eq!(
            resolve(serde_json::json!({
                "task_id": "bash-bg",
                "task_type": "local_bash",
                "description": "sleep 3 && echo bg",
            })),
            super::ClaudeTaskTarget::Subagent("toolu_outer".to_string())
        );
        // Explicit parent_task_id wins when the description is absent.
        assert_eq!(
            resolve(serde_json::json!({
                "task_id": "bash-parent",
                "task_type": "local_bash",
                "description": "",
                "parent_task_id": "task-outer",
            })),
            super::ClaudeTaskTarget::Subagent("toolu_outer".to_string())
        );
        // A root-owned tool stays on the root thread.
        assert_eq!(
            resolve(serde_json::json!({
                "task_id": "root-bg",
                "task_type": "local_bash",
                "description": "root job",
            })),
            super::ClaudeTaskTarget::Root
        );
        assert_eq!(
            super::claude_task_activity_target(
                &state,
                &super::ClaudeTaskTarget::Subagent("toolu_outer".to_string()),
                "root-thread",
                "root-turn",
            ),
            Some(("child-outer".to_string(), "subagent-child-outer".to_string()))
        );
    }

    #[test]
    fn claude_info_permission_refusal_and_background_warnings_match_upstream() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-warning-notices") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-notice-warn");
        harness.start_turn("thread-notice-warn", "turn-notice-warn", "warningnotices");
        assert_eq!(
            harness.wait_turn_state("thread-notice-warn", "turn-notice-warn"),
            "completed"
        );
        let rows = claude_turn_activity_rows("thread-notice-warn", "turn-notice-warn");
        let warnings: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        let messages: Vec<&str> = warnings
            .iter()
            .map(|row| row.payload["message"].as_str().unwrap_or(""))
            .collect();
        // Info/unblocking Stop feedback stay out; the removal-only and
        // ambient-only background snapshots announce nothing; unknown
        // subtypes and message types never reach the transcript.
        assert_eq!(
            messages,
            vec![
                "PostToolUse hook flagged lint errors",
                "Stop says: tests still fail",
                "sleep 120",
                "beta",
                "Sentinel was denied: end of stream",
                "The model declined this request.",
            ]
        );
        for warning in &warnings {
            assert_eq!(warning.tone, "info");
        }
        let summaries: Vec<&str> = warnings.iter().map(|row| row.summary.as_str()).collect();
        assert_eq!(
            summaries,
            vec![
                "Runtime warning",
                "Runtime warning",
                "Moved to background",
                "Moved to background",
                "Runtime warning",
                "Runtime warning",
            ]
        );
        // Background notices carry the SDK message on `data` so ingestion can
        // fold outstanding tasks; only the second snapshot has two live tasks.
        assert_eq!(
            warnings[2].payload["nativeEventType"],
            serde_json::json!("background_tasks_changed")
        );
        assert_eq!(
            warnings[3].payload["nativeEventType"],
            serde_json::json!("background_tasks_changed")
        );
        let second_task_ids: Vec<&str> = warnings[3].payload["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .collect();
        assert_eq!(second_task_ids, vec!["bg-1", "bg-2"]);
        assert_eq!(
            warnings[4].payload["data"]["tool_name"],
            serde_json::json!("Sentinel")
        );
        assert_eq!(
            warnings[5].payload["data"]["subtype"],
            serde_json::json!("model_refusal_no_fallback")
        );
        for warning in &warnings[..2] {
            assert!(warning.payload.get("nativeEventType").is_none());
        }
        assert!(warnings[4].payload.get("nativeEventType").is_none());
        assert!(warnings[5].payload.get("nativeEventType").is_none());
        let completed = rows
            .iter()
            .find(|row| row.kind == "turn.completed")
            .expect("turn.completed row");
        assert!(
            warnings
                .iter()
                .all(|warning| warning.sequence < completed.sequence)
        );
        harness.wait_parked("thread-notice-warn");
    }

    #[test]
    fn claude_task_lifecycle_ownership_routes_to_child_threads() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-task-ownership") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-task-owner");
        harness.start_turn("thread-task-owner", "turn-task-owner", "taskownership");
        assert_eq!(
            harness.wait_turn_state("thread-task-owner", "turn-task-owner"),
            "completed"
        );

        let root_rows = claude_turn_activity_rows("thread-task-owner", "turn-task-owner");
        let started = root_rows
            .iter()
            .find(|row| row.kind == "task.started")
            .expect("root task.started");
        assert_eq!(started.summary, "local_agent task started");
        assert_eq!(started.payload["taskId"], serde_json::json!("task-outer"));
        assert_eq!(started.payload["taskType"], serde_json::json!("local_agent"));
        assert_eq!(
            started.payload["subagentType"],
            serde_json::json!("worker-low")
        );
        assert_eq!(started.payload["toolUseId"], serde_json::json!("toolu_outer"));
        assert_eq!(started.payload["detail"], serde_json::json!("Outer worker"));
        let paused = root_rows
            .iter()
            .find(|row| row.kind == "task.updated")
            .expect("root task.updated");
        assert_eq!(paused.summary, "Task paused");
        assert_eq!(paused.payload["status"], serde_json::json!("paused"));
        assert_eq!(
            paused.payload["toolUseId"],
            serde_json::json!("toolu_outer")
        );
        // The foreground task left open at turn end is settled on the root.
        let settled = root_rows
            .iter()
            .find(|row| row.kind == "task.completed")
            .expect("foreground task.completed at turn end");
        assert_eq!(settled.summary, "Task completed");
        assert_eq!(settled.payload["taskId"], serde_json::json!("task-outer"));
        assert_eq!(settled.payload["status"], serde_json::json!("completed"));

        let child_tid: String = {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.query_row(
                "SELECT thread_id FROM projection_threads \
                 WHERE parent_thread_id = 'thread-task-owner' AND title = 'Outer worker'",
                [],
                |row| row.get(0),
            )
            .expect("child thread for outer worker")
        };
        let child_rows = claude_thread_activity_rows(&child_tid);
        for row in &root_rows {
            assert!(
                row.payload["taskId"] != serde_json::json!("bash-bg"),
                "subagent background task leaked onto the root thread: {row:?}"
            );
        }
        let child_warnings: Vec<_> = child_rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(child_warnings.len(), 1);
        assert_eq!(
            child_warnings[0].payload["message"],
            serde_json::json!("Sleep briefly then echo bg")
        );
        assert_eq!(child_warnings[0].summary, "Moved to background");
        assert_eq!(
            child_warnings[0].payload["nativeEventType"],
            serde_json::json!("background_tasks_changed")
        );
        let child_task_ids: Vec<&str> = child_warnings[0].payload["data"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .collect();
        assert_eq!(child_task_ids, vec!["bash-bg"]);

        let child_started = child_rows
            .iter()
            .find(|row| row.kind == "task.started")
            .expect("child task.started");
        assert_eq!(child_started.summary, "local_bash task started");
        assert_eq!(child_started.payload["taskId"], serde_json::json!("bash-bg"));
        assert_eq!(
            child_started.payload["taskType"],
            serde_json::json!("local_bash")
        );
        assert_eq!(
            child_started.payload["toolUseId"],
            serde_json::json!("toolu_bg_bash")
        );
        assert_eq!(
            child_started.payload["detail"],
            serde_json::json!("Sleep briefly then echo bg")
        );
        let child_progress = child_rows
            .iter()
            .find(|row| row.kind == "task.progress")
            .expect("child task.progress");
        assert_eq!(child_progress.summary, "Reasoning update");
        assert_eq!(
            child_progress.payload["description"],
            serde_json::json!("Running sleep")
        );
        assert_eq!(
            child_progress.payload["lastToolName"],
            serde_json::json!("Bash")
        );
        let child_updated = child_rows
            .iter()
            .find(|row| row.kind == "task.updated" && row.payload.get("status").is_some())
            .expect("child task.updated");
        assert_eq!(child_updated.summary, "Task updated");
        assert_eq!(
            child_updated.payload["status"],
            serde_json::json!("completed")
        );
        assert!(root_rows
            .iter()
            .chain(child_rows.iter())
            .all(|row| !row.payload.to_string().contains("late dropped")));
        assert_eq!(
            child_rows
                .iter()
                .filter(|row| row.kind == "runtime.warning")
                .count(),
            1,
            "terminal task must not resurface in a lagging background snapshot"
        );
        harness.wait_parked("thread-task-owner");
    }

    #[test]
    fn claude_background_notices_suppress_and_resurface_like_upstream() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-background-resurface") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-bg-surface");
        harness.start_turn(
            "thread-bg-surface",
            "turn-bg-surface",
            "backgroundresurface",
        );
        assert_eq!(
            harness.wait_turn_state("thread-bg-surface", "turn-bg-surface"),
            "completed"
        );
        let rows = claude_turn_activity_rows("thread-bg-surface", "turn-bg-surface");
        let warnings: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        let messages: Vec<&str> = warnings
            .iter()
            .map(|row| row.payload["message"].as_str().unwrap_or(""))
            .collect();
        // A task_updated backgrounding patch never pre-seeds the snapshot, a
        // foreground patch lets the next snapshot re-announce, and terminal
        // evidence suppresses a lagging re-list.
        assert_eq!(
            messages,
            vec![
                "sleep 5",
                "first background run",
                "second background run",
            ]
        );
        for warning in &warnings {
            assert_eq!(warning.summary, "Moved to background");
            assert_eq!(
                warning.payload["nativeEventType"],
                serde_json::json!("background_tasks_changed")
            );
        }
        let task_updates: Vec<_> = rows
            .iter()
            .filter(|row| {
                row.kind == "task.updated" && row.payload["taskId"] == serde_json::json!("bg-returning")
            })
            .collect();
        let background_states: Vec<_> = task_updates
            .iter()
            .filter_map(|row| row.payload.get("isBackgrounded").and_then(serde_json::Value::as_bool))
            .collect();
        assert_eq!(background_states, vec![false, true]);
        assert!(task_updates
            .iter()
            .any(|row| row.payload["status"] == serde_json::json!("completed")
                && row.payload["detail"] == serde_json::json!("done")));
        assert!(rows
            .iter()
            .all(|row| !row.payload.to_string().contains("future_unknown_subtype")));
        harness.wait_parked("thread-bg-surface");
    }

    #[test]
    fn claude_context_usage_warning_emits_once_before_usage_update() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK.lock().unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-context-warnings") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-ctx-warn");
        harness.start_turn("thread-ctx-warn", "turn-ctx-warn", "contextwarn");
        assert_eq!(
            harness.wait_turn_state("thread-ctx-warn", "turn-ctx-warn"),
            "completed"
        );
        let rows = claude_turn_activity_rows("thread-ctx-warn", "turn-ctx-warn");
        let warnings: Vec<_> = rows
            .iter()
            .filter(|row| row.kind == "runtime.warning")
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].tone, "info");
        assert_eq!(warnings[0].summary, "Runtime warning");
        assert_eq!(
            warnings[0].payload["message"],
            serde_json::json!(
                "Claude context is above 80% of the 200k auto-compact budget (~170k logical prompt tokens (~170k cached reads, 2 new/cache-write)). Consider compacting or starting a fresh thread; cached reads cost less than fresh input."
            )
        );
        let usage_update = rows
            .iter()
            .find(|row| row.kind == "context-window.updated")
            .expect("context-window.updated row");
        assert!(warnings[0].sequence < usage_update.sequence);
        assert_eq!(warnings[0].payload["detail"], warnings[0].payload["message"]);
        assert!(warnings[0].payload.get("data").is_none());
        harness.wait_parked("thread-ctx-warn");
    }

    #[test]
    fn claude_runtime_warning_error_activity_shapes_match_upstream_projection() {
        let edge_detail = serde_json::json!({"errorCode": "edge_blocked", "attempt": 1});
        let (summary, payload) = super::claude_runtime_warning_activity(
            "Request retry 1/3 in 1s (HTTP 403 Cloudflare block).",
            Some(&edge_detail),
        );
        assert_eq!(summary, "Runtime warning");
        assert_eq!(
            payload["message"],
            serde_json::json!("Request retry 1/3 in 1s (HTTP 403 Cloudflare block).")
        );
        assert_eq!(payload["detail"], payload["message"]);
        assert_eq!(payload["data"], edge_detail);
        assert!(payload.get("willRetry").is_none());
        assert!(payload.get("nativeEventType").is_none());
        assert!(payload.get("usageLimit").is_none());

        let rate_detail = serde_json::json!({"errorCode": "rate_limit"});
        let (summary, payload) = super::claude_runtime_warning_activity(
            "Claude rate limit reached. Wait briefly, then retry.",
            Some(&rate_detail),
        );
        assert_eq!(summary, "Runtime warning");
        assert_eq!(payload["data"], rate_detail);
        assert!(payload.get("willRetry").is_none());

        let retry_frame = serde_json::json!({
            "type": "system",
            "subtype": "api_retry",
            "attempt": 3,
            "max_retries": 3,
            "error_status": 503,
            "error": "overloaded",
        });
        let (retry_message, retry_detail) =
            super::claude_api_retry_warning(&retry_frame).expect("third api retry warning");
        assert_eq!(retry_message, "Claude API error (HTTP 503), retrying.");
        assert_eq!(retry_detail["willRetry"], serde_json::json!(true));
        let (summary, payload) =
            super::claude_runtime_warning_activity(&retry_message, Some(&retry_detail));
        assert_eq!(summary, "Provider retrying");
        assert_eq!(
            payload["message"],
            serde_json::json!("Claude API error (HTTP 503), retrying.")
        );
        assert_eq!(payload["willRetry"], serde_json::json!(true));
        assert_eq!(payload["nativeEventType"], serde_json::json!("api_retry"));
        assert_eq!(payload["data"]["subtype"], serde_json::json!("api_retry"));
        assert_eq!(payload["data"]["willRetry"], serde_json::json!(true));

        let payload = super::claude_runtime_error_activity(
            "Claude is not authenticated.\nsecond line",
            Some("authentication_failed"),
        );
        assert_eq!(
            payload["message"],
            serde_json::json!("Claude is not authenticated.")
        );
        assert_eq!(payload["class"], serde_json::json!("provider_error"));
        assert_eq!(
            payload["errorCode"],
            serde_json::json!("authentication_failed")
        );

        let payload = super::claude_runtime_error_activity("boom at file:///tmp/run.ts:12:3", None);
        assert_eq!(payload["message"], serde_json::json!("boom"));
        assert!(payload.get("errorCode").is_none());
        let payload =
            super::claude_runtime_error_activity("boom at fn (/tmp/run.ts:12:3)", None);
        assert_eq!(payload["message"], serde_json::json!("boom"));

        let long = "x".repeat(2_000);
        let truncated = super::claude_truncate_activity_detail(&long, 500);
        assert_eq!(truncated.len(), 500);
        assert!(truncated.ends_with("..."));
    }

    #[test]
    fn claude_api_retry_warning_filters_early_attempts_like_upstream() {
        let warning = |attempt: serde_json::Value,
                       max_retries: serde_json::Value,
                       error: serde_json::Value,
                       error_status: serde_json::Value| {
            super::claude_api_retry_warning(&serde_json::json!({
                "type": "system",
                "subtype": "api_retry",
                "attempt": attempt,
                "max_retries": max_retries,
                "error": error,
                "error_status": error_status,
            }))
        };

        assert!(warning(
            serde_json::json!(1),
            serde_json::json!(3),
            serde_json::json!("overloaded"),
            serde_json::json!(503)
        )
        .is_none());
        assert!(warning(
            serde_json::json!(2),
            serde_json::json!(3),
            serde_json::json!("overloaded"),
            serde_json::json!(503)
        )
        .is_none());
        assert_eq!(
            warning(
                serde_json::json!(3),
                serde_json::json!(3),
                serde_json::json!("overloaded"),
                serde_json::json!(503)
            )
            .expect("third attempt warning")
            .0,
            "Claude API error (HTTP 503), retrying."
        );
        assert_eq!(
            warning(
                serde_json::json!(1),
                serde_json::json!(3),
                serde_json::json!("rate_limit"),
                serde_json::json!(429)
            )
            .expect("rate limited retry warns immediately")
            .0,
            "Claude API error (rate limited), retrying."
        );
        assert_eq!(
            warning(
                serde_json::json!(1),
                serde_json::json!(10),
                serde_json::json!("rate_limit"),
                serde_json::json!(429)
            )
            .expect("rate limit warns below attempt threshold")
            .0,
            "Claude API error (rate limited), retrying."
        );
        assert_eq!(
            warning(
                serde_json::json!(2),
                serde_json::json!(2),
                serde_json::json!("overloaded"),
                serde_json::json!(null)
            )
            .expect("last allowed attempt")
            .0,
            "Claude API error (connection error), retrying."
        );
        assert_eq!(
            warning(
                serde_json::json!(1),
                serde_json::json!(1),
                serde_json::json!("overloaded"),
                serde_json::json!(503)
            )
            .expect("single attempt retries visibly")
            .0,
            "Claude API error (HTTP 503), retrying."
        );
    }

    #[test]
    fn claude_terminal_result_status_matches_upstream_failure_gating() {
        let rate_error = super::ClaudeAssistantError {
            code: "rate_limit".to_string(),
            message: "Claude rate limit reached. Wait briefly, then retry.".to_string(),
            http_status: None,
        };
        let error_success = serde_json::json!({"subtype": "success", "is_error": true});
        assert_eq!(
            super::claude_terminal_result_status(&error_success, Some(&rate_error), false),
            "failed"
        );
        let during_execution = serde_json::json!({
            "subtype": "error_during_execution",
            "is_error": true,
        });
        assert_eq!(
            super::claude_terminal_result_status(
                &during_execution,
                Some(&rate_error),
                true
            ),
            "interrupted"
        );
        assert_eq!(
            super::claude_terminal_result_status(&during_execution, None, true),
            "interrupted"
        );
        let cancelled = serde_json::json!({
            "subtype": "error_during_execution",
            "is_error": true,
            "errors": ["Request cancelled"],
        });
        assert_eq!(
            super::claude_terminal_result_status(&cancelled, None, false),
            "cancelled"
        );
        let interrupted = serde_json::json!({
            "subtype": "error_during_execution",
            "is_error": false,
            "errors": ["Interrupted by user"],
        });
        assert_eq!(
            super::claude_terminal_result_status(&interrupted, None, false),
            "interrupted"
        );
        let failed = serde_json::json!({
            "subtype": "error_during_execution",
            "is_error": true,
            "errors": ["Server failure"],
        });
        assert_eq!(
            super::claude_terminal_result_status(&failed, None, false),
            "failed"
        );
    }

    #[test]
    fn starting_turn_cancellation_is_retained_before_running_registration() {
        let thread_id = format!(
            "starting-cancel-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let (cancelled, registration) = super::begin_starting_turn_cancellation(&thread_id);
        assert!(!cancelled.load(std::sync::atomic::Ordering::SeqCst));
        super::cancel_turn(&thread_id);
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!super::RUNNING
            .lock()
            .unwrap()
            .contains_key(&thread_id));
        drop(registration);
        assert!(!super::STARTING_CANCEL
            .lock()
            .unwrap()
            .contains_key(&thread_id));
    }

    #[test]
    fn cancel_turn_interrupts_active_compact_process() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap();
        let Some(mut harness) = FakeClaudeHarness::new("claude-compact-cancel") else {
            eprintln!("skipping: python unavailable");
            return;
        };
        harness.create_thread("thread-compact-cancel");
        harness.start_turn(
            "thread-compact-cancel",
            "turn-compact-cancel",
            "/compact waitinterrupt",
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while claude_test_log_lines(&harness.prompt_log) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "active /compact prompt was not dispatched"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        super::cancel_turn("thread-compact-cancel");
        assert_eq!(
            harness.wait_turn_state("thread-compact-cancel", "turn-compact-cancel"),
            "interrupted"
        );
    }
}
