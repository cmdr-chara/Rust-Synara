//! Native `automation.*` WS-RPC handlers (list/getMemory/run triage/delete/
//! subscribe). Reads run against a byte copy of state.sqlite; writes require
//! `SYNARA_NO_UPSTREAM` (upstream holds the db lock otherwise).

use std::sync::OnceLock;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use tokio::sync::broadcast;

use crate::orchestration_engine::open_state_rw;
use crate::orchestration_snapshot::open_state_copy;
use crate::todo::WsErr;

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

const AUTOMATION_EVENT_BUFFER: usize = 1024;

fn event_sender() -> &'static broadcast::Sender<Value> {
    static SENDER: OnceLock<broadcast::Sender<Value>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, _) = broadcast::channel(AUTOMATION_EVENT_BUFFER);
        tx
    })
}

/// Subscribes to automation service events, mirroring upstream
/// `AutomationService.streamEvents`. Events are published only after their
/// write commits; there is no replay buffer.
pub fn subscribe_events() -> broadcast::Receiver<Value> {
    event_sender().subscribe()
}

fn publish_event(event: Value) {
    let _ = event_sender().send(event);
}

/// Upstream `sanitizeAutomationStreamEvent` strips provider launch options
/// before a definition crosses the stream boundary. `definition_from_row`
/// already omits `providerOptions`; keep the sanitizer at the publication
/// boundary so no caller can leak it.
fn sanitize_definition_for_stream(definition: &Value) -> Value {
    let mut sanitized = definition.clone();
    if let Some(object) = sanitized.as_object_mut() {
        object.remove("providerOptions");
    }
    sanitized
}

/// Upstream `withoutAutomationRunProviderOptions`: permission snapshots keep
/// their shape, but provider launch options never cross the stream boundary.
fn sanitize_run_for_stream(run: &Value) -> Value {
    let mut sanitized = run.clone();
    if let Some(snapshot) = sanitized
        .get_mut("permissionSnapshot")
        .and_then(Value::as_object_mut)
    {
        snapshot.remove("providerOptions");
    }
    sanitized
}

pub(crate) fn publish_run_upserted(run: &Value) {
    publish_event(json!({
        "type": "run-upserted",
        "run": sanitize_run_for_stream(run),
    }));
}

/// Reload a durably written run and publish its sanitized stream shape. Used
/// by executor-owned transitions after their write or transaction commits.
pub(crate) fn publish_run_upserted_for_id(conn: &Connection, run_id: &str) {
    if let Ok(run) = load_run(conn, run_id) {
        publish_run_upserted(&run);
    }
}

fn publish_definition_upserted(definition: &Value) {
    publish_event(json!({
        "type": "definition-upserted",
        "definition": sanitize_definition_for_stream(definition),
    }));
}

/// Reload a durably written definition and publish its sanitized stream shape.
/// Used by executor-owned transitions after their write or transaction commits.
pub(crate) fn publish_definition_upserted_for_id(conn: &Connection, automation_id: &str) {
    if let Ok(definition) = load_definition_on(conn, automation_id) {
        publish_definition_upserted(&definition);
    }
}

fn publish_definition_deleted(automation_id: &str) {
    publish_event(json!({
        "type": "definition-deleted",
        "automationId": automation_id,
    }));
}

fn no_upstream() -> bool {
    true
}

fn iso_now() -> String {
    std::process::Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub(crate) const SCHEDULE_JITTER_SALT_SETTING_KEY: &str = "schedule-jitter-salt";

/// Upstream `getOrCreateInstallSalt`: persist one random installation salt
/// that seeds deterministic per-automation schedule phase offsets.
pub(crate) fn get_or_create_install_salt(conn: &Connection, now: &str) -> Result<String, WsErr> {
    use base64::Engine as _;
    let generated =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(crate::os_random::random_bytes(32));
    conn.execute(
        "INSERT OR IGNORE INTO automation_settings (setting_key, setting_value, updated_at) \
         VALUES (?1, ?2, ?3)",
        params![SCHEDULE_JITTER_SALT_SETTING_KEY, generated, now],
    )
    .map_err(|e| err(format!("Failed to initialize automation schedule jitter. {e}")))?;
    conn.query_row(
        "SELECT setting_value FROM automation_settings WHERE setting_key = ?1",
        params![SCHEDULE_JITTER_SALT_SETTING_KEY],
        |row| row.get::<_, String>(0),
    )
    .map_err(|e| err(format!("Failed to initialize automation schedule jitter. {e}")))
}

/// Opens the state db copy and runs `f` on the connection.
fn with_state_copy<T>(
    message: &'static str,
    f: impl FnOnce(&Connection) -> Result<T, WsErr>,
) -> Result<T, WsErr> {
    let Some(copy) = open_state_copy() else {
        return Err(err(message));
    };
    f(&copy.conn)
}

fn json_col(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<String>>(idx) {
        Ok(Some(s)) => serde_json::from_str(&s).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn opt_str(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<String>>(idx) {
        Ok(Some(s)) => Value::String(s),
        _ => Value::Null,
    }
}

fn opt_int(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<i64>>(idx) {
        Ok(Some(n)) => json!(n),
        _ => Value::Null,
    }
}

fn sval(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, String>(idx) {
        Ok(s) => Value::String(s),
        _ => Value::Null,
    }
}

fn definition_from_row(row: &rusqlite::Row) -> Map<String, Value> {
    let mut d = Map::new();
    d.insert("id".into(), sval(row, 0));
    d.insert("projectId".into(), sval(row, 1));
    d.insert("sourceThreadId".into(), opt_str(row, 2));
    d.insert("name".into(), sval(row, 3));
    d.insert("prompt".into(), sval(row, 4));
    d.insert("schedule".into(), json_col(row, 5));
    d.insert(
        "enabled".into(),
        json!(row.get::<_, i64>(6).unwrap_or(0) == 1),
    );
    d.insert("nextRunAt".into(), opt_str(row, 7));
    // Schema requires a concrete ModelSelection; legacy rows may carry null
    // when the automation never pinned one — fall back to the engine default.
    let ms = json_col(row, 8);
    let ms = if ms.is_null() {
        crate::orchestration_engine::default_model_selection()
    } else {
        ms
    };
    d.insert("modelSelection".into(), ms);
    // providerOptions (col 9) is stripped from the wire list shape.
    d.insert("runtimeMode".into(), sval(row, 10));
    d.insert("interactionMode".into(), sval(row, 11));
    d.insert("worktreeMode".into(), sval(row, 12));
    d.insert("mode".into(), sval(row, 13));
    d.insert("targetThreadId".into(), opt_str(row, 14));
    d.insert("proposalState".into(), opt_str(row, 15));
    // optional non-nullable on the wire: fall back to the upstream default
    {
        let v = sval(row, 16);
        if !v.is_null() {
            d.insert("notificationPolicy".into(), v);
        }
    }
    d.insert(
        "heartbeatCooldownSeconds".into(),
        json!(row.get::<_, i64>(17).unwrap_or(60)),
    );
    d.insert("maxIterations".into(), opt_int(row, 18));
    d.insert("stopAfterConsecutiveFailures".into(), opt_int(row, 19));
    d.insert(
        "consecutiveFailureCount".into(),
        json!(row.get::<_, i64>(20).unwrap_or(0)),
    );
    d.insert("disabledReason".into(), opt_str(row, 21));
    d.insert("disabledAt".into(), opt_str(row, 22));
    {
        let v = json_col(row, 23);
        d.insert(
            "completionPolicy".into(),
            if v.is_null() {
                json!({"type": "none"})
            } else {
                v
            },
        );
    }
    d.insert(
        "completionPolicyVersion".into(),
        json!(row.get::<_, i64>(24).unwrap_or(0)),
    );
    {
        let v = sval(row, 25);
        if !v.is_null() {
            d.insert("completionPolicyUpdatedAt".into(), v);
        }
    }
    d.insert(
        "minimumIntervalSeconds".into(),
        json!(row.get::<_, i64>(26).unwrap_or(60)),
    );
    d.insert("maxRuntimeSeconds".into(), opt_int(row, 27));
    {
        let v = json_col(row, 28);
        d.insert(
            "retryPolicy".into(),
            if v.is_null() {
                json!({"type": "none"})
            } else {
                v
            },
        );
    }
    {
        let v = sval(row, 29);
        d.insert(
            "misfirePolicy".into(),
            if v.is_null() { json!("coalesce") } else { v },
        );
    }
    d.insert(
        "acknowledgedRisks".into(),
        match json_col(row, 30) {
            Value::Array(a) => Value::Array(a),
            _ => json!([]),
        },
    );
    d.insert(
        "iterationCount".into(),
        json!(row.get::<_, i64>(31).unwrap_or(0)),
    );
    d.insert(
        "managedByProject".into(),
        json!(row.get::<_, i64>(32).unwrap_or(0) == 1),
    );
    d.insert("createdAt".into(), sval(row, 33));
    d.insert("updatedAt".into(), sval(row, 34));
    d.insert("archivedAt".into(), opt_str(row, 35));
    d
}

const DEF_COLS: &str = "automation_id, project_id, source_thread_id, name, prompt, \
    schedule_json, enabled, next_run_at, model_selection_json, provider_options_json, \
    runtime_mode, interaction_mode, worktree_mode, mode, target_thread_id, proposal_state, \
    COALESCE(notification_policy,'all'), COALESCE(heartbeat_cooldown_seconds,60), \
    max_iterations, stop_after_consecutive_failures, COALESCE(consecutive_failure_count,0), \
    disabled_reason, disabled_at, completion_policy_json, COALESCE(completion_policy_version,0), \
    COALESCE(completion_policy_updated_at, updated_at, created_at, '1970-01-01T00:00:00.000Z'), \
    COALESCE(minimum_interval_seconds,60), max_runtime_seconds, retry_policy_json, \
    misfire_policy, acknowledged_risks_json, COALESCE(iteration_count,0), \
    COALESCE(managed_by_project,0), created_at, updated_at, archived_at";

fn run_from_row(row: &rusqlite::Row) -> Map<String, Value> {
    let mut r = Map::new();
    r.insert("id".into(), sval(row, 0));
    r.insert("automationId".into(), sval(row, 1));
    r.insert("projectId".into(), sval(row, 2));
    r.insert("threadId".into(), opt_str(row, 3));
    r.insert("turnId".into(), opt_str(row, 4));
    // DB rows written by an earlier executor use 'schedule'; the wire schema
    // literal is 'scheduled'. Map at read time so legacy rows decode.
    let trigger_type = sval(row, 5);
    let trigger_type = if trigger_type.as_str() == Some("schedule") {
        json!("scheduled")
    } else {
        trigger_type
    };
    r.insert("trigger".into(), json!({ "type": trigger_type }));
    r.insert("status".into(), sval(row, 6));
    r.insert("scheduledFor".into(), sval(row, 7));
    r.insert("deferredUntil".into(), opt_str(row, 8));
    r.insert("claimedBy".into(), opt_str(row, 9));
    r.insert("claimedAt".into(), opt_str(row, 10));
    r.insert("leaseExpiresAt".into(), opt_str(row, 11));
    r.insert("startedAt".into(), opt_str(row, 12));
    r.insert("finishedAt".into(), opt_str(row, 13));
    r.insert("threadCreateCommandId".into(), opt_str(row, 14));
    r.insert("turnStartCommandId".into(), opt_str(row, 15));
    r.insert("messageId".into(), opt_str(row, 16));
    r.insert("error".into(), opt_str(row, 17));
    let result = json_col(row, 18);
    if result.is_null() {
        r.insert("result".into(), Value::Null);
    } else {
        r.insert("result".into(), result);
    }
    // Legacy rows written before the permission snapshot capture have '{}'
    // here, which fails the client's schema decode and takes the whole
    // transport down. Backfill a schema-valid object on read.
    let snap = json_col(row, 19);
    let snap = if snap.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        let fallback_ms = crate::orchestration_engine::default_model_selection();
        json!({
            "provider": fallback_ms.get("provider").cloned().unwrap_or(json!("codex")),
            "modelSelection": fallback_ms,
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "worktreeMode": "auto",
            "allowedCapabilities": [],
            "createdAt": sval(row, 20),
        })
    } else {
        snap
    };
    r.insert("permissionSnapshot".into(), snap);
    r.insert("createdAt".into(), sval(row, 20));
    r.insert("updatedAt".into(), sval(row, 21));
    r
}

const RUN_COLS: &str = "run_id, automation_id, project_id, thread_id, turn_id, trigger_type, \
    status, scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at, \
    started_at, finished_at, thread_create_command_id, turn_start_command_id, message_id, \
    error, result_json, permission_snapshot_json, created_at, updated_at";

fn list_definitions(
    conn: &Connection,
    project_id: Option<&str>,
    include_archived: bool,
) -> Result<Vec<Value>, WsErr> {
    let mut out = Vec::new();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {DEF_COLS} FROM automation_definitions \
             WHERE (?1 IS NULL OR project_id = ?1) \
               AND (?2 = 1 OR archived_at IS NULL) \
             ORDER BY updated_at DESC, automation_id ASC"
        ))
        .map_err(|e| err(e.to_string()))?;
    let rows = stmt
        .query_map(params![project_id, include_archived as i64], |r| {
            Ok(definition_from_row(r))
        })
        .map_err(|e| err(e.to_string()))?;
    for r in rows.flatten() {
        out.push(Value::Object(r));
    }
    Ok(out)
}

fn list_runs(
    conn: &Connection,
    project_id: Option<&str>,
    include_archived: bool,
) -> Result<Vec<Value>, WsErr> {
    let mut out = Vec::new();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT run_id, runs.automation_id, runs.project_id, thread_id, turn_id, trigger_type, \
             status, scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at, \
             started_at, finished_at, thread_create_command_id, turn_start_command_id, message_id, \
             error, result_json, permission_snapshot_json, runs.created_at, runs.updated_at \
             FROM automation_runs runs \
             INNER JOIN automation_definitions definitions \
               ON definitions.automation_id = runs.automation_id \
             WHERE (?1 IS NULL OR runs.project_id = ?1) \
               AND (?2 = 1 OR definitions.archived_at IS NULL) \
             ORDER BY runs.scheduled_for DESC, runs.run_id DESC LIMIT 500"
        ))
        .map_err(|e| err(e.to_string()))?;
    let rows = stmt
        .query_map(params![project_id, include_archived as i64], |r| {
            Ok(run_from_row(r))
        })
        .map_err(|e| err(e.to_string()))?;
    for r in rows.flatten() {
        out.push(Value::Object(r));
    }
    Ok(out)
}

fn list_memories(conn: &Connection) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT automation_id, content, updated_at FROM automation_memory ORDER BY updated_at DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(json!({
                "automationId": r.get::<_, String>(0).unwrap_or_default(),
                "content": r.get::<_, String>(1).unwrap_or_default(),
                "updatedAt": r.get::<_, String>(2).unwrap_or_default(),
            }))
        }) {
            for v in rows.flatten() {
                out.push(v);
            }
        }
    }
    out
}

fn load_run(conn: &Connection, run_id: &str) -> Result<Value, WsErr> {
    conn.query_row(
        &format!("SELECT {RUN_COLS} FROM automation_runs WHERE run_id = ?1"),
        params![run_id],
        |r| Ok(Value::Object(run_from_row(r))),
    )
    .map_err(|_| err("Failed to update automation run."))
}

fn write_run_result(
    conn: &Connection,
    run_id: &str,
    result: Value,
    now: &str,
) -> Result<(), WsErr> {
    conn.execute(
        "UPDATE automation_runs SET result_json = ?2, updated_at = ?3 WHERE run_id = ?1",
        params![run_id, result.to_string(), now],
    )
    .map_err(|e| err(e.to_string()))?;
    Ok(())
}

fn result_defaults(run: &Value) -> Map<String, Value> {
    match run.get("result") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::from_iter([
            ("outcome".into(), json!("unknown")),
            ("summary".into(), Value::Null),
            ("unread".into(), json!(true)),
            ("archivedAt".into(), Value::Null),
        ]),
    }
}

/// Upstream `AutomationService.list` sanitizes both collections before
/// returning them, so a non-stream caller never sees provider launch options.
fn list_result_on(conn: &Connection, payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload
        .get("projectId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let include_archived = payload
        .get("includeArchived")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let definitions = list_definitions(conn, project_id.as_deref(), include_archived)?
        .iter()
        .map(sanitize_definition_for_stream)
        .collect::<Vec<_>>();
    let runs = list_runs(conn, project_id.as_deref(), include_archived)?
        .iter()
        .map(sanitize_run_for_stream)
        .collect::<Vec<_>>();
    Ok(json!({
        "definitions": definitions,
        "runs": runs,
        "memories": list_memories(conn),
    }))
}

fn list_result(payload: &Value) -> Result<Value, WsErr> {
    with_state_copy("Failed to list automations.", |conn| {
        list_result_on(conn, payload)
    })
}

pub(crate) fn load_definition_on(conn: &Connection, id: &str) -> Result<Value, WsErr> {
    conn.query_row(
        &format!("SELECT {DEF_COLS} FROM automation_definitions WHERE automation_id = ?1"),
        params![id],
        |r| Ok(Value::Object(definition_from_row(r))),
    )
    .map_err(|_| err("Automation was not found."))
}

fn load_definition(conn: &Connection, id: &str) -> Result<Value, WsErr> {
    load_definition_on(conn, id)
}

pub(crate) fn list_runs_for_definition(
    conn: &Connection,
    automation_id: &str,
    limit: i64,
) -> Result<Vec<Value>, WsErr> {
    let mut out = Vec::new();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {RUN_COLS} FROM automation_runs \
             WHERE automation_id = ?1 \
             ORDER BY scheduled_for DESC, run_id DESC LIMIT ?2"
        ))
        .map_err(|e| err(e.to_string()))?;
    let rows = stmt
        .query_map(params![automation_id, limit], |r| Ok(run_from_row(r)))
        .map_err(|e| err(e.to_string()))?;
    for r in rows.flatten() {
        out.push(Value::Object(r));
    }
    Ok(out)
}

pub(crate) fn get_memory_on(
    conn: &Connection,
    automation_id: &str,
) -> Result<Option<Value>, WsErr> {
    conn.query_row(
        "SELECT automation_id, content, updated_at FROM automation_memory \
         WHERE automation_id = ?1",
        params![automation_id],
        |r| {
            Ok(json!({
                "automationId": r.get::<_, String>(0).unwrap_or_default(),
                "content": r.get::<_, String>(1).unwrap_or_default(),
                "updatedAt": r.get::<_, String>(2).unwrap_or_default(),
            }))
        },
    )
    .optional()
    .map_err(|_| err("Failed to load automation memory."))
}

const AUTOMATION_MEMORY_INJECTION_MAX_BYTES: usize = 8 * 1024;
const AUTOMATION_MEMORY_TRUNCATION_MARKER: &str = "[... older automation memory truncated ...]\n";

pub(crate) fn automation_memory_for_envelope(content: &str) -> String {
    let bytes = content.as_bytes();
    if bytes.len() <= AUTOMATION_MEMORY_INJECTION_MAX_BYTES {
        return if content.is_empty() {
            "(empty)".to_string()
        } else {
            content.to_string()
        };
    }
    let marker_bytes = AUTOMATION_MEMORY_TRUNCATION_MARKER.len();
    let suffix_budget = AUTOMATION_MEMORY_INJECTION_MAX_BYTES.saturating_sub(marker_bytes);
    let mut start = bytes.len().saturating_sub(suffix_budget);
    while start < bytes.len() && (bytes[start] & 0xc0) == 0x80 {
        start += 1;
    }
    format!(
        "{AUTOMATION_MEMORY_TRUNCATION_MARKER}{}",
        String::from_utf8_lossy(&bytes[start..])
    )
}

fn project_exists(conn: &Connection, project_id: &str) -> Result<(), WsErr> {
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |r| r.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    if n == 0 {
        return Err(err(format!("Project \"{project_id}\" was not found.")));
    }
    Ok(())
}

const FAST_INTERVAL_ACKNOWLEDGED_MINIMUM_SECONDS: i64 = 1;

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

fn has_risk(acknowledged_risks: &[String], risk: &str) -> bool {
    acknowledged_risks.iter().any(|acknowledged| acknowledged == risk)
}

fn risk_acknowledgement_error(
    runtime_mode: &str,
    worktree_mode: &str,
    acknowledged_risks: &[String],
) -> Option<&'static str> {
    if runtime_mode == "full-access" && !has_risk(acknowledged_risks, "full-access") {
        return Some("Automation full-access mode requires an explicit acknowledgement.");
    }
    if worktree_mode == "local" && !has_risk(acknowledged_risks, "local-checkout") {
        return Some("Automation local checkout mode requires an explicit acknowledgement.");
    }
    None
}

fn effective_minimum_interval_seconds(
    minimum_interval_seconds: i64,
    acknowledged_risks: &[String],
) -> i64 {
    if has_risk(acknowledged_risks, "fast-interval")
        && minimum_interval_seconds == MINIMUM_INTERVAL_SECONDS
    {
        FAST_INTERVAL_ACKNOWLEDGED_MINIMUM_SECONDS
    } else {
        minimum_interval_seconds
    }
}

fn fast_interval_policy_error(
    schedule: &Value,
    enabled: bool,
    max_iterations: Option<i64>,
    acknowledged_risks: &[String],
    now: &str,
) -> Result<Option<String>, String> {
    let spacing_seconds =
        crate::automation_schedule::compute_schedule_spacing_seconds(schedule, now)?;
    let Some(spacing_seconds) = spacing_seconds else {
        return Ok(None);
    };
    if spacing_seconds >= MINIMUM_INTERVAL_SECONDS {
        return Ok(None);
    }
    if !has_risk(acknowledged_risks, "fast-interval") {
        return Ok(Some(format!(
            "Automation schedule must run at least {MINIMUM_INTERVAL_SECONDS} seconds apart."
        )));
    }
    let exceeds_fast_iteration_cap = max_iterations
        .map(|max| max > FAST_INTERVAL_MAX_ITERATIONS)
        .unwrap_or(true);
    if enabled && exceeds_fast_iteration_cap {
        return Ok(Some(format!(
            "Fast interval automations must set max iterations to {FAST_INTERVAL_MAX_ITERATIONS} runs or fewer."
        )));
    }
    Ok(None)
}

fn validate_schedule_policy(
    schedule: &Value,
    enabled: bool,
    max_iterations: Option<i64>,
    minimum_interval_seconds: i64,
    acknowledged_risks: &[String],
    now: &str,
) -> Result<(), WsErr> {
    let spacing_seconds =
        crate::automation_schedule::compute_schedule_spacing_seconds(schedule, now)
            .map_err(err)?;
    if let Some(message) =
        fast_interval_policy_error(schedule, enabled, max_iterations, acknowledged_risks, now)
            .map_err(err)?
    {
        return Err(err(message));
    }
    let minimum_interval_seconds =
        effective_minimum_interval_seconds(minimum_interval_seconds, acknowledged_risks);
    if let Some(spacing_seconds) = spacing_seconds
        && spacing_seconds < minimum_interval_seconds
    {
        return Err(err(format!(
            "Automation schedule must run at least {minimum_interval_seconds} seconds apart."
        )));
    }
    let next_run_at = crate::automation_schedule::compute_next_run_at(schedule, now, None)
        .map_err(err)?;
    let schedule_type = schedule.get("type").and_then(Value::as_str).unwrap_or("");
    if enabled
        && schedule_type != "manual"
        && schedule_type != "project-event"
        && next_run_at.is_none()
    {
        return Err(err("Automation schedule must have a future run time."));
    }
    Ok(())
}

fn validate_execution_policies(retry_policy: &Value) -> Result<(), WsErr> {
    let policy_type = retry_policy
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("none");
    if policy_type == "none" {
        Ok(())
    } else {
        Err(err("Automation retry policies are not supported yet."))
    }
}

fn validate_risk_acknowledgements(
    runtime_mode: &str,
    worktree_mode: &str,
    acknowledged_risks: &[String],
) -> Result<(), WsErr> {
    match risk_acknowledgement_error(runtime_mode, worktree_mode, acknowledged_risks) {
        Some(message) => Err(err(message)),
        None => Ok(()),
    }
}

fn validate_dedicated_provider_update(
    conn: &Connection,
    current: &Value,
    updated_mode: &str,
    updated_provider: &str,
) -> Result<(), WsErr> {
    let current_mode = current.get("mode").and_then(Value::as_str).unwrap_or("");
    let current_provider = current
        .get("modelSelection")
        .and_then(|selection| selection.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if current_mode != "dedicated"
        || updated_mode != "dedicated"
        || current_provider == updated_provider
    {
        return Ok(());
    }
    let automation_id = current
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let active_runs: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM automation_runs \
             WHERE automation_id = ?1 \
               AND status IN ('pending', 'claimed', 'running', 'waiting-for-approval')",
            params![automation_id],
            |row| row.get(0),
        )
        .map_err(|e| err(e.to_string()))?;
    if active_runs > 0 {
        return Err(err(
            "A dedicated automation cannot change providers while a run is active.",
        ));
    }
    let Some(target_thread_id) = current.get("targetThreadId").and_then(Value::as_str) else {
        return Ok(());
    };
    let thread_row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT model_selection_json, latest_turn_id FROM projection_threads \
             WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![target_thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let Some((model_selection_json, latest_turn_id)) = thread_row else {
        return Err(err(
            "The dedicated automation's task was not found. Create a new automation to use another provider.",
        ));
    };
    let session_provider = conn
        .query_row(
            "SELECT provider_name FROM projection_thread_sessions WHERE thread_id = ?1",
            params![target_thread_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| err(e.to_string()))?
        .flatten()
        .filter(|provider| !provider.trim().is_empty());
    let has_turn = latest_turn_id
        .as_deref()
        .is_some_and(|turn| !turn.is_empty())
        || conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projection_turns \
                 WHERE thread_id = ?1 AND turn_id IS NOT NULL AND turn_id <> '')",
                params![target_thread_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| err(e.to_string()))?
            != 0;
    let bound_provider = session_provider.or_else(|| {
        if !has_turn {
            return None;
        }
        model_selection_json
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|selection| {
                selection
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
    });
    if let Some(bound_provider) = bound_provider {
        if bound_provider != updated_provider {
            return Err(err(format!(
                "This dedicated automation continues a task bound to \"{bound_provider}\". Keep that provider or create a new automation."
            )));
        }
    }
    Ok(())
}

fn create(payload: &Value) -> Result<Value, WsErr> {
    if payload["schedule"]["type"].as_str() == Some("project-event") {
        return Err(err(
            "Project-event automations are reserved for the Project Coordinator and cannot be created from ordinary automation editing.",
        ));
    }
    let conn = open_state_rw().map_err(|_| err("Failed to create automation."))?;
    let now = crate::todo::iso_now_ms();
    create_on(&conn, payload, &now)
}

fn create_on(conn: &Connection, payload: &Value, now: &str) -> Result<Value, WsErr> {
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    project_exists(conn, project_id)?;
    let schedule = payload
        .get("schedule")
        .cloned()
        .unwrap_or(Value::Null);
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_iterations = payload.get("maxIterations").and_then(Value::as_i64);
    let minimum_interval_seconds = payload
        .get("minimumIntervalSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(MINIMUM_INTERVAL_SECONDS);
    let acknowledged_risks = string_array(payload.get("acknowledgedRisks"));
    let runtime_mode = payload
        .get("runtimeMode")
        .and_then(Value::as_str)
        .unwrap_or("approval-required");
    let worktree_mode = payload
        .get("worktreeMode")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let retry_policy = match payload.get("retryPolicy") {
        Some(value) if value.is_object() => value.clone(),
        _ => json!({"type": "none"}),
    };
    validate_schedule_policy(
        &schedule,
        enabled,
        max_iterations,
        minimum_interval_seconds,
        &acknowledged_risks,
        now,
    )?;
    validate_execution_policies(&retry_policy)?;
    validate_risk_acknowledgements(runtime_mode, worktree_mode, &acknowledged_risks)?;
    let id = crate::orchestration_engine::uuid_v4();
    let schedule_install_salt = get_or_create_install_salt(conn, now)?;
    let stop_after = match payload.get("stopAfterConsecutiveFailures") {
        None => Some(3),
        Some(Value::Null) => None,
        Some(value) => value.as_i64(),
    };
    let max_runtime_seconds = match payload.get("maxRuntimeSeconds") {
        None => Some(3600),
        Some(Value::Null) => None,
        Some(value) => value.as_i64(),
    };
    // A created automation must become fireable: compute the first occurrence
    // from its schedule. Manual/project-event schedules yield no next run.
    let initial_next_run: Option<String> =
        crate::automation_schedule::compute_next_run_at(
            &schedule,
            now,
            Some((&schedule_install_salt, &id)),
        )
        .map_err(err)?;
    let notification_policy = payload
        .get("notificationPolicy")
        .and_then(Value::as_str)
        .unwrap_or("all");
    let heartbeat_cooldown_seconds = payload
        .get("heartbeatCooldownSeconds")
        .and_then(Value::as_i64)
        .unwrap_or(60);
    let completion_policy = payload
        .get("completionPolicy")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| json!({"type": "none"}));
    let risks_json = Value::Array(
        acknowledged_risks
            .iter()
            .map(|risk| json!(risk))
            .collect(),
    )
    .to_string();
    let model_selection_json = payload
        .get("modelSelection")
        .cloned()
        .unwrap_or(Value::Null)
        .to_string();
    let provider_options_json = payload
        .get("providerOptions")
        .cloned()
        .unwrap_or(Value::Null)
        .to_string();
    conn.execute(
        "INSERT INTO automation_definitions \
         (automation_id, project_id, source_thread_id, name, prompt, schedule_json, \
          enabled, next_run_at, model_selection_json, provider_options_json, \
          runtime_mode, interaction_mode, worktree_mode, mode, target_thread_id, \
          proposal_state, notification_policy, heartbeat_cooldown_seconds, \
          max_iterations, stop_after_consecutive_failures, stop_on_error, \
          minimum_interval_seconds, max_runtime_seconds, retry_policy_json, \
          misfire_policy, acknowledged_risks_json, completion_policy_json, \
          completion_policy_version, completion_policy_updated_at, iteration_count, \
          managed_by_project, created_at, updated_at) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18, \
                 ?19,?20,?21,?22,?23,?24,?25,?26,?27,1,?28,0,0,?28,?28)",
        rusqlite::params![
            id,
            project_id,
            payload.get("sourceThreadId").and_then(Value::as_str),
            payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Automation"),
            payload
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            schedule.to_string(),
            if enabled { 1 } else { 0 },
            initial_next_run,
            model_selection_json,
            provider_options_json,
            runtime_mode,
            payload
                .get("interactionMode")
                .and_then(Value::as_str)
                .unwrap_or("default"),
            worktree_mode,
            payload
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("standalone"),
            payload.get("targetThreadId").and_then(Value::as_str),
            payload.get("proposalState").and_then(Value::as_str),
            notification_policy,
            heartbeat_cooldown_seconds,
            max_iterations,
            stop_after,
            1,
            minimum_interval_seconds,
            max_runtime_seconds,
            retry_policy.to_string(),
            payload
                .get("misfirePolicy")
                .and_then(Value::as_str)
                .unwrap_or("coalesce"),
            risks_json,
            completion_policy.to_string(),
            now,
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    let definition = load_definition(conn, &id)?;
    publish_definition_upserted(&definition);
    Ok(definition)
}

fn same_completion_policy(left: &Value, right: &Value) -> bool {
    let left_type = left.get("type").and_then(Value::as_str).unwrap_or("none");
    let right_type = right.get("type").and_then(Value::as_str).unwrap_or("none");
    if left_type != right_type {
        return false;
    }
    if left_type == "none" {
        return true;
    }
    left.get("stopWhen") == right.get("stopWhen")
        && left.get("confidenceThreshold") == right.get("confidenceThreshold")
}

const AUTOMATION_DEFINITION_UPDATE_MAX_ATTEMPTS: usize = 3;

fn update(payload: &Value) -> Result<Value, WsErr> {
    let conn = open_state_rw().map_err(|_| err("Failed to update automation."))?;
    let now = crate::todo::iso_now_ms();
    update_on(&conn, payload, &now)
}

fn next_definition_updated_at(previous_updated_at: &str, candidate: &str) -> String {
    let previous = parse_iso_ms_opt(previous_updated_at);
    let candidate_ms = parse_iso_ms_opt(candidate);
    match (previous, candidate_ms) {
        (Some(previous_ms), Some(candidate_ms)) if candidate_ms <= previous_ms => {
            crate::todo::iso_from_ms(previous_ms + 1)
        }
        _ => candidate.to_string(),
    }
}

fn update_on(conn: &Connection, payload: &Value, now: &str) -> Result<Value, WsErr> {
    update_on_with_before_save(conn, payload, now, &|_, _| Ok(()))
}

fn update_on_with_before_save(
    conn: &Connection,
    payload: &Value,
    now: &str,
    before_save: &dyn Fn(&Connection, usize) -> Result<(), WsErr>,
) -> Result<Value, WsErr> {
    if payload.get("proposalState").is_some() {
        return Err(err(
            "Automation proposal state can only change through proposal resolution.",
        ));
    }
    for attempt in 1..=AUTOMATION_DEFINITION_UPDATE_MAX_ATTEMPTS {
        match update_attempt_on(conn, payload, now, attempt, before_save)? {
            Some(updated) => {
                publish_definition_upserted(&updated);
                return Ok(updated);
            }
            None if attempt < AUTOMATION_DEFINITION_UPDATE_MAX_ATTEMPTS => continue,
            None => return Err(err("The automation changed while saving. Try again.")),
        }
    }
    unreachable!()
}

fn update_attempt_on(
    conn: &Connection,
    payload: &Value,
    now: &str,
    attempt: usize,
    before_save: &dyn Fn(&Connection, usize) -> Result<(), WsErr>,
) -> Result<Option<Value>, WsErr> {
    let id = payload["id"]
        .as_str()
        .or_else(|| payload["automationId"].as_str())
        .unwrap_or_default();
    let existing = load_definition(conn, id)?;
    if existing.get("proposalState").and_then(Value::as_str) == Some("pending") {
        return Err(err(
            "Pending automation proposals must be accepted or dismissed first.",
        ));
    }
    let expected_updated_at = existing
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let now = now.to_string();
    let schedule_provided = payload
        .get("schedule")
        .is_some_and(|value| !value.is_null());
    let schedule = match payload.get("schedule") {
        Some(value) if !value.is_null() => value.clone(),
        _ => existing.get("schedule").cloned().unwrap_or(Value::Null),
    };
    let schedule_type = schedule.get("type").and_then(Value::as_str).unwrap_or("");
    let existing_next_run_at = existing
        .get("nextRunAt")
        .and_then(Value::as_str)
        .map(str::to_string);
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            existing
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
    let max_iterations = if payload.get("maxIterations").is_some() {
        payload.get("maxIterations").and_then(Value::as_i64)
    } else {
        existing.get("maxIterations").and_then(Value::as_i64)
    };
    let minimum_interval_seconds = if payload.get("minimumIntervalSeconds").is_some() {
        payload
            .get("minimumIntervalSeconds")
            .and_then(Value::as_i64)
            .unwrap_or(MINIMUM_INTERVAL_SECONDS)
    } else {
        existing
            .get("minimumIntervalSeconds")
            .and_then(Value::as_i64)
            .unwrap_or(MINIMUM_INTERVAL_SECONDS)
    };
    let acknowledged_risks = if payload
        .get("acknowledgedRisks")
        .is_some_and(|value| !value.is_null())
    {
        string_array(payload.get("acknowledgedRisks"))
    } else {
        string_array(existing.get("acknowledgedRisks"))
    };
    let runtime_mode = payload
        .get("runtimeMode")
        .and_then(Value::as_str)
        .or_else(|| existing.get("runtimeMode").and_then(Value::as_str))
        .unwrap_or("approval-required");
    let worktree_mode = payload
        .get("worktreeMode")
        .and_then(Value::as_str)
        .or_else(|| existing.get("worktreeMode").and_then(Value::as_str))
        .unwrap_or("auto");
    let retry_policy = match payload.get("retryPolicy") {
        Some(value) if !value.is_null() => value.clone(),
        _ => existing
            .get("retryPolicy")
            .cloned()
            .unwrap_or_else(|| json!({"type": "none"})),
    };
    validate_schedule_policy(
        &schedule,
        enabled,
        max_iterations,
        minimum_interval_seconds,
        &acknowledged_risks,
        &now,
    )?;
    validate_execution_policies(&retry_policy)?;
    validate_risk_acknowledgements(runtime_mode, worktree_mode, &acknowledged_risks)?;
    let updated_mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .or_else(|| existing.get("mode").and_then(Value::as_str))
        .unwrap_or("standalone");
    let updated_model_selection = match payload.get("modelSelection") {
        Some(value) if value.is_object() => value,
        _ => existing.get("modelSelection").unwrap_or(&Value::Null),
    };
    let updated_provider = updated_model_selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    validate_dedicated_provider_update(conn, &existing, updated_mode, updated_provider)?;
    // Lists intentionally omit providerOptions. An edit that moves a run to
    // another account or model must not inherit the previous launch options.
    let identity = |selection: &Value| {
        let provider = selection["provider"].as_str().unwrap_or_default();
        (
            provider.to_owned(),
            selection["instanceId"].as_str().unwrap_or(provider).to_owned(),
            selection["model"].clone(),
        )
    };
    let provider_options = payload.get("providerOptions").filter(|v| v.is_object()).cloned()
        .or_else(|| (identity(updated_model_selection) != identity(&existing["modelSelection"]))
            .then(|| json!({})));
    before_save(conn, attempt)?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(e.to_string()))?;
    let next_updated_at = next_definition_updated_at(&expected_updated_at, &now);
    let changed = tx
        .execute(
            "UPDATE automation_definitions SET updated_at = ?2 \
             WHERE automation_id = ?1 AND updated_at = ?3",
            rusqlite::params![id, next_updated_at, expected_updated_at],
        )
        .map_err(|e| err(e.to_string()))?;
    if changed != 1 {
        return Ok(None);
    }
    // apply provided fields only
    let sets: Vec<(&str, Value)> = [
        ("name", payload.get("name").cloned()),
        ("prompt", payload.get("prompt").cloned()),
        (
            "model_selection_json",
            payload.get("modelSelection").cloned(),
        ),
        ("provider_options_json", provider_options),
        ("runtime_mode", payload.get("runtimeMode").cloned()),
        ("interaction_mode", payload.get("interactionMode").cloned()),
        ("worktree_mode", payload.get("worktreeMode").cloned()),
        ("mode", payload.get("mode").cloned()),
    ]
    .into_iter()
    .filter(|(_, v)| v.is_some())
    .map(|(k, v)| (k, v.unwrap()))
    .collect();
    for (col, v) in sets {
        let sql = format!("UPDATE automation_definitions SET {col} = ?2 WHERE automation_id = ?1");
        let bound = if v.is_string() {
            v.as_str().unwrap_or_default().to_string()
        } else {
            v.to_string()
        };
        tx.execute(&sql, rusqlite::params![id, bound])
            .map_err(|e| err(e.to_string()))?;
    }
    if let Some(target) = payload.get("targetThreadId") {
        tx.execute(
            "UPDATE automation_definitions SET target_thread_id = ?2 WHERE automation_id = ?1",
            rusqlite::params![id, target.as_str()],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    let next_run_at: Option<String> = if matches!(schedule_type, "manual" | "project-event") {
        None
    } else if schedule_provided {
        let schedule_install_salt = get_or_create_install_salt(&tx, &now)?;
        match crate::automation_schedule::compute_next_run_at(
            &schedule,
            &now,
            Some((&schedule_install_salt, id)),
        ) {
            Ok(next) => next,
            Err(_) => existing_next_run_at.clone(),
        }
    } else if existing_next_run_at.is_some() {
        existing_next_run_at.clone()
    } else {
        let schedule_install_salt = get_or_create_install_salt(&tx, &now)?;
        crate::automation_schedule::compute_next_run_at(
            &schedule,
            &now,
            Some((&schedule_install_salt, id)),
        )
        .ok()
        .flatten()
    };
    if schedule_provided {
        tx.execute(
            "UPDATE automation_definitions SET schedule_json = ?2, next_run_at = ?3 \
             WHERE automation_id = ?1",
            rusqlite::params![id, schedule.to_string(), next_run_at],
        )
        .map_err(|e| err(e.to_string()))?;
    } else if matches!(schedule_type, "manual" | "project-event")
        || existing_next_run_at.is_none()
    {
        tx.execute(
            "UPDATE automation_definitions SET next_run_at = ?2 \
             WHERE automation_id = ?1",
            rusqlite::params![id, next_run_at],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    if let Some(policy) = payload.get("completionPolicy").filter(|v| !v.is_null()) {
        let current = existing
            .get("completionPolicy")
            .cloned()
            .unwrap_or_else(|| json!({"type": "none"}));
        if !same_completion_policy(&current, policy) {
            let version = existing
                .get("completionPolicyVersion")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            tx.execute(
                "UPDATE automation_definitions \
                 SET completion_policy_json = ?2, completion_policy_version = ?3, \
                     completion_policy_updated_at = ?4 \
                 WHERE automation_id = ?1",
                rusqlite::params![id, policy.to_string(), version, now],
            )
            .map_err(|e| err(e.to_string()))?;
        }
    }
    if let Some(notification_policy) = payload
        .get("notificationPolicy")
        .filter(|v| !v.is_null())
    {
        tx.execute(
            "UPDATE automation_definitions SET notification_policy = ?2 \
             WHERE automation_id = ?1",
            rusqlite::params![id, notification_policy.as_str().unwrap_or("all")],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    if let Some(risks) = payload.get("acknowledgedRisks").filter(|v| !v.is_null()) {
        tx.execute(
            "UPDATE automation_definitions SET acknowledged_risks_json = ?2 \
             WHERE automation_id = ?1",
            rusqlite::params![id, risks.to_string()],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    if let Some(misfire_policy) = payload.get("misfirePolicy").filter(|v| !v.is_null()) {
        tx.execute(
            "UPDATE automation_definitions SET misfire_policy = ?2 \
             WHERE automation_id = ?1",
            rusqlite::params![
                id,
                misfire_policy.as_str().unwrap_or("coalesce")
            ],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    if let Some(en) = payload.get("enabled") {
        let on = en.as_bool().unwrap_or(false);
        tx.execute(
            "UPDATE automation_definitions SET enabled = ?2, \
             disabled_reason = CASE WHEN ?2 = 1 THEN NULL ELSE disabled_reason END, \
             disabled_at = CASE WHEN ?2 = 1 THEN NULL ELSE disabled_at END \
             WHERE automation_id = ?1",
            rusqlite::params![id, if on { 1 } else { 0 }],
        )
        .map_err(|e| err(e.to_string()))?;
    }
    for (col, key) in [
        ("max_iterations", "maxIterations"),
        (
            "stop_after_consecutive_failures",
            "stopAfterConsecutiveFailures",
        ),
        ("minimum_interval_seconds", "minimumIntervalSeconds"),
        ("max_runtime_seconds", "maxRuntimeSeconds"),
    ] {
        if let Some(v) = payload.get(key) {
            if v.is_null() {
                let _ = tx.execute(
                    &format!(
                        "UPDATE automation_definitions SET {col} = NULL WHERE automation_id = ?1"
                    ),
                    [id],
                );
            } else if let Some(n) = v.as_i64() {
                tx.execute(
                    &format!(
                        "UPDATE automation_definitions SET {col} = ?2 WHERE automation_id = ?1"
                    ),
                    rusqlite::params![id, n],
                )
                .map_err(|e| err(e.to_string()))?;
            }
        }
    }
    tx.commit().map_err(|e| err(e.to_string()))?;
    Ok(Some(load_definition(conn, id)?))
}

fn resolve_proposal(payload: &Value) -> Result<Value, WsErr> {
    let conn = open_state_rw().map_err(|_| err("Failed to resolve automation proposal."))?;
    let now = crate::todo::iso_now_ms();
    resolve_proposal_on(&conn, payload, &now)
}

fn resolve_proposal_on(conn: &Connection, payload: &Value, now: &str) -> Result<Value, WsErr> {
    let id = payload["automationId"].as_str().unwrap_or_default();
    let resolution = payload["resolution"].as_str().unwrap_or_default();
    let def = load_definition(conn, id)?;
    if def["proposalState"].as_str() != Some("pending") {
        return Err(err("Automation proposal is no longer pending."));
    }
    let accepted = resolution == "accepted";
    let schedule = def.get("schedule").cloned().unwrap_or(Value::Null);
    let next_run_at: Option<String> = if accepted {
        let acknowledged_risks = string_array(def.get("acknowledgedRisks"));
        let max_iterations = def.get("maxIterations").and_then(Value::as_i64);
        let minimum_interval_seconds = def
            .get("minimumIntervalSeconds")
            .and_then(Value::as_i64)
            .unwrap_or(MINIMUM_INTERVAL_SECONDS);
        validate_schedule_policy(
            &schedule,
            true,
            max_iterations,
            minimum_interval_seconds,
            &acknowledged_risks,
            now,
        )?;
        let schedule_install_salt = get_or_create_install_salt(conn, now)?;
        crate::automation_schedule::compute_next_run_at(
            &schedule,
            now,
            Some((&schedule_install_salt, id)),
        )
        .map_err(err)?
    } else {
        None
    };
    let changed = conn
        .execute(
            "UPDATE automation_definitions SET enabled = ?2, next_run_at = ?3, \
             proposal_state = ?4, archived_at = ?5, updated_at = ?6 \
             WHERE automation_id = ?1 AND proposal_state = 'pending'",
            rusqlite::params![
                id,
                if accepted { 1 } else { 0 },
                next_run_at,
                resolution,
                if accepted { None } else { Some(now.to_string()) },
                now,
            ],
        )
        .map_err(|e| err(e.to_string()))?;
    if changed != 1 {
        return Err(err("Automation proposal is no longer pending."));
    }
    let definition = load_definition(conn, id)?;
    if accepted {
        publish_definition_upserted(&definition);
    } else {
        publish_definition_deleted(id);
    }
    Ok(json!({"definition": definition}))
}

fn delete(payload: &Value) -> Result<Value, WsErr> {
    if !no_upstream() {
        return Err(err("automation writes require SYNARA_NO_UPSTREAM."));
    }
    let conn = open_state_rw().map_err(|_| err("Failed to delete automation."))?;
    let id = payload
        .get("id")
        .or_else(|| payload.get("automationId"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| err("Failed to delete automation."))?;
    let now = iso_now();
    delete_on(&conn, id, &now)
}

fn cancelled_run_result() -> Value {
    json!({
        "outcome": "needs-attention",
        "summary": "Automation run was cancelled.",
        "severity": "warning",
        "unread": true,
        "archivedAt": null,
    })
}

fn interrupt_command_for_run(run: &Value, now: &str) -> Option<Value> {
    let thread_id = run
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())?;
    let run_id = run.get("id").and_then(Value::as_str).unwrap_or_default();
    let mut command = Map::new();
    command.insert("type".into(), json!("thread.turn.interrupt"));
    command.insert("commandId".into(), json!(format!("automation:{run_id}:interrupt")));
    command.insert("threadId".into(), json!(thread_id));
    if let Some(turn_id) = run
        .get("turnId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        command.insert("turnId".into(), json!(turn_id));
    }
    command.insert("createdAt".into(), json!(now));
    Some(Value::Object(command))
}

fn interrupt_automation_run_best_effort(run: &Value, now: &str) {
    let Some(command) = interrupt_command_for_run(run, now) else {
        return;
    };
    let run_id = run.get("id").and_then(Value::as_str).unwrap_or_default();
    if let Err(error) =
        crate::orchestration_engine::handle("orchestration.dispatchCommand", &command)
    {
        eprintln!(
            "automation run interrupt failed for {run_id}: {}",
            error.0
        );
    }
}

fn cancel_run_on(conn: &Connection, run_id: &str, now: &str) -> Result<Value, WsErr> {
    conn.execute(
        "UPDATE automation_runs \
         SET status='cancelled', finished_at=?2, updated_at=?2, \
             deferred_until=NULL, lease_expires_at=NULL, claimed_by=NULL \
         WHERE run_id=?1 AND status IN ('pending','claimed','running','waiting-for-approval')",
        params![run_id, now],
    )
    .map_err(|_| err("Failed to cancel automation run."))?;
    let run = load_run(conn, run_id).map_err(|_| err("Failed to cancel automation run."))?;
    if run.get("status").and_then(Value::as_str) == Some("cancelled") {
        write_run_result(conn, run_id, cancelled_run_result(), now)
            .map_err(|_| err("Failed to update automation run result."))?;
        let updated = load_run(conn, run_id)
            .map_err(|_| err("Failed to update automation run result."))?;
        interrupt_automation_run_best_effort(&updated, now);
        publish_run_upserted(&updated);
        return Ok(updated);
    }
    publish_run_upserted(&run);
    Ok(run)
}

/// Upstream `AutomationService.markRunRead`: persist the unread flag and
/// publish the sanitized run only after the row update commits.
fn mark_run_read_on(
    conn: &Connection,
    run_id: &str,
    unread: bool,
    now: &str,
) -> Result<Value, WsErr> {
    let run = load_run(conn, run_id)?;
    let mut result = result_defaults(&run);
    result.insert("unread".into(), json!(unread));
    write_run_result(conn, run_id, Value::Object(result), now)?;
    let updated = load_run(conn, run_id)?;
    publish_run_upserted(&updated);
    Ok(updated)
}

/// Upstream `AutomationService.archiveRun`: archiving clears unread and stamps
/// `archivedAt`; unarchiving keeps the current unread flag and clears the
/// stamp. Publish only after the row update commits.
fn archive_run_on(
    conn: &Connection,
    run_id: &str,
    archived: bool,
    now: &str,
) -> Result<Value, WsErr> {
    let run = load_run(conn, run_id)?;
    let mut result = result_defaults(&run);
    if archived {
        result.insert("unread".into(), json!(false));
    }
    result.insert(
        "archivedAt".into(),
        if archived { json!(now) } else { Value::Null },
    );
    write_run_result(conn, run_id, Value::Object(result), now)?;
    let updated = load_run(conn, run_id)?;
    publish_run_upserted(&updated);
    Ok(updated)
}

fn delete_on(conn: &Connection, id: &str, now: &str) -> Result<Value, WsErr> {
    // Cancel any active runs first (best effort).
    let mut stmt = conn
        .prepare(
            "SELECT run_id FROM automation_runs \
             WHERE automation_id = ?1 AND status IN ('pending','claimed','running','waiting-for-approval') \
             ORDER BY created_at ASC, run_id ASC",
        )
        .map_err(|_| err("Failed to delete automation."))?;
    let active: Vec<String> = stmt
        .query_map(params![id], |r| r.get::<_, String>(0))
        .map_err(|_| err("Failed to delete automation."))?
        .flatten()
        .collect();
    for run_id in active {
        let _ = cancel_run_on(conn, &run_id, now);
    }
    conn.execute(
        "UPDATE automation_definitions \
         SET archived_at=?2, updated_at=?2, enabled=0 \
         WHERE automation_id=?1",
        params![id, now],
    )
    .map_err(|_| err("Failed to delete automation."))?;
    publish_definition_deleted(id);
    Ok(json!({}))
}

pub(crate) const HEARTBEAT_DEFER_RETRY_MS: i64 = 15_000;
pub(crate) const HEARTBEAT_DEFER_WINDOW_MS: i64 = 10 * 60_000;
pub(crate) const MINIMUM_INTERVAL_SECONDS: i64 = 60;
pub(crate) const FAST_INTERVAL_MAX_ITERATIONS: i64 = 10;

#[derive(Clone)]
pub(crate) struct AutomationDefinitionData {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub prompt: String,
    pub schedule: Value,
    pub enabled: bool,
    pub next_run_at: Option<String>,
    pub model_selection: Value,
    pub runtime_mode: String,
    pub interaction_mode: String,
    pub worktree_mode: String,
    pub mode: String,
    pub target_thread_id: Option<String>,
    pub proposal_state: Option<String>,
    pub heartbeat_cooldown_seconds: i64,
    pub max_iterations: Option<i64>,
    pub stop_after_consecutive_failures: Option<i64>,
    pub consecutive_failure_count: i64,
    pub disabled_reason: Option<String>,
    pub disabled_at: Option<String>,
    pub completion_policy: Value,
    pub completion_policy_version: i64,
    pub completion_policy_updated_at: String,
    pub minimum_interval_seconds: i64,
    pub max_runtime_seconds: Option<i64>,
    pub misfire_policy: String,
    pub acknowledged_risks: Vec<String>,
    pub iteration_count: i64,
    pub managed_by_project: bool,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: Option<String>,
}

pub(crate) const DEF_LOAD_COLS: &str =
    "automation_id, project_id, name, prompt, schedule_json, enabled, next_run_at, \
     model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, target_thread_id, \
     proposal_state, COALESCE(heartbeat_cooldown_seconds,60), max_iterations, \
     stop_after_consecutive_failures, COALESCE(consecutive_failure_count,0), disabled_reason, \
     disabled_at, COALESCE(completion_policy_json,'{\"type\":\"none\"}'), \
     COALESCE(completion_policy_version,0), \
     COALESCE(completion_policy_updated_at, updated_at, created_at, '1970-01-01T00:00:00.000Z'), \
     COALESCE(minimum_interval_seconds,60), max_runtime_seconds, \
     COALESCE(misfire_policy,'coalesce'), COALESCE(acknowledged_risks_json,'[]'), \
     COALESCE(iteration_count,0), COALESCE(managed_by_project,0), created_at, updated_at, archived_at";

pub(crate) fn definition_from_load_row(
    row: &rusqlite::Row,
) -> rusqlite::Result<AutomationDefinitionData> {
    let schedule_json: String = row.get(4)?;
    let model_selection_json: Option<String> = row.get(7)?;
    let completion_policy_json: String = row.get(20)?;
    let misfire_policy: Option<String> = row.get(25)?;
    let acknowledged_risks_json: Option<String> = row.get(26)?;
    let acknowledged_risks = acknowledged_risks_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .into_iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(AutomationDefinitionData {
        id: row.get(0)?,
        project_id: row.get(1)?,
        name: row.get(2)?,
        prompt: row.get(3)?,
        schedule: serde_json::from_str(&schedule_json).unwrap_or_else(|_| json!({})),
        enabled: row.get::<_, i64>(5)? != 0,
        next_run_at: row.get(6)?,
        model_selection: model_selection_json
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .unwrap_or(Value::Null),
        runtime_mode: row.get(8)?,
        interaction_mode: row.get(9)?,
        worktree_mode: row.get(10)?,
        mode: row.get(11)?,
        target_thread_id: row.get(12)?,
        proposal_state: row.get(13)?,
        heartbeat_cooldown_seconds: row.get(14)?,
        max_iterations: row.get(15)?,
        stop_after_consecutive_failures: row.get(16)?,
        consecutive_failure_count: row.get(17)?,
        disabled_reason: row.get(18)?,
        disabled_at: row.get(19)?,
        completion_policy: serde_json::from_str(&completion_policy_json)
            .unwrap_or_else(|_| json!({"type": "none"})),
        completion_policy_version: row.get(21)?,
        completion_policy_updated_at: row.get(22)?,
        minimum_interval_seconds: row.get(23)?,
        max_runtime_seconds: row.get(24)?,
        misfire_policy: misfire_policy.unwrap_or_else(|| "coalesce".to_string()),
        acknowledged_risks,
        iteration_count: row.get(27)?,
        managed_by_project: row.get::<_, i64>(28)? != 0,
        created_at: row.get(29)?,
        updated_at: row.get(30)?,
        archived_at: row.get(31)?,
    })
}

pub(crate) fn load_definition_data(
    conn: &Connection,
    automation_id: &str,
) -> Result<Option<AutomationDefinitionData>, WsErr> {
    conn.query_row(
        &format!(
            "SELECT {DEF_LOAD_COLS} FROM automation_definitions WHERE automation_id = ?1"
        ),
        params![automation_id],
        definition_from_load_row,
    )
    .optional()
    .map_err(|e| err(e.to_string()))
}

pub(crate) fn parse_iso_ms_opt(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

pub(crate) fn automation_requires_target_thread(mode: &str) -> bool {
    mode == "heartbeat"
}

pub(crate) fn automation_continues_thread(mode: &str) -> bool {
    mode == "heartbeat" || mode == "dedicated"
}

pub(crate) fn continuation_thread_id(definition: &AutomationDefinitionData) -> Option<String> {
    if automation_continues_thread(&definition.mode) {
        definition
            .target_thread_id
            .clone()
            .filter(|thread_id| !thread_id.is_empty())
    } else {
        None
    }
}

/// Mirrors upstream `heartbeatDeferState`: retry after 15s, capped by the
/// ten-minute window measured from the run's scheduled occurrence.
pub(crate) fn heartbeat_defer_state(scheduled_for: &str, now: &str) -> (bool, String) {
    let now_ms = parse_iso_ms_opt(now);
    let safe_now_ms = now_ms.unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let safe_scheduled_for_ms = parse_iso_ms_opt(scheduled_for).unwrap_or(safe_now_ms);
    let deadline_ms = safe_scheduled_for_ms + HEARTBEAT_DEFER_WINDOW_MS;
    let expired = safe_now_ms >= deadline_ms;
    let deferred_until_ms = std::cmp::min(safe_now_ms + HEARTBEAT_DEFER_RETRY_MS, deadline_ms);
    (expired, crate::todo::iso_from_ms(deferred_until_ms))
}

pub(crate) fn heartbeat_thread_run_state(
    conn: &Connection,
    thread_id: &str,
) -> Result<(i64, i64), WsErr> {
    let active_runs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM automation_runs \
             WHERE thread_id = ?1 \
               AND status IN ('pending', 'claimed', 'running', 'waiting-for-approval')",
            params![thread_id],
            |row| row.get(0),
        )
        .map_err(|e| err(format!("Failed to count active automation runs. {e}")))?;
    let pending_completion_evaluations: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM automation_pending_completion_evaluations WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .map_err(|e| err(format!("Failed to count pending automation stop evaluations. {e}")))?;
    Ok((active_runs, pending_completion_evaluations))
}

/// Upstream `continuationEligibility`: returns `Some(reason)` when the target
/// thread cannot accept a continuation run, `None` when it is eligible.
pub(crate) fn continuation_eligibility(
    conn: &Connection,
    definition: &AutomationDefinitionData,
    now: &str,
) -> Result<Option<String>, WsErr> {
    let Some(target_thread_id) = continuation_thread_id(definition) else {
        return Ok(Some("Heartbeat target thread was not found.".to_string()));
    };
    let shell: Option<(i64, i64)> = conn
        .query_row(
            "SELECT COALESCE(pending_approval_count,0), COALESCE(pending_user_input_count,0) \
             FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            params![target_thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("Failed to load heartbeat target state. {e}")))?;
    let Some((pending_approval_count, pending_user_input_count)) = shell else {
        return Ok(Some("Heartbeat target thread was not found.".to_string()));
    };
    let session: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, active_turn_id FROM projection_thread_sessions \
             WHERE thread_id = ?1 LIMIT 1",
            params![target_thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| err(format!("Failed to load heartbeat target state. {e}")))?;
    let latest_turn: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT turn_id, state, completed_at FROM projection_turns \
             WHERE thread_id = ?1 AND turn_id IS NOT NULL \
             ORDER BY requested_at DESC, turn_id DESC LIMIT 1",
            params![target_thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|e| err(format!("Failed to load heartbeat target state. {e}")))?;

    let in_flight = latest_turn
        .as_ref()
        .map(|(_, state, _)| state == "running")
        .unwrap_or(false)
        || session
            .as_ref()
            .map(|(status, active_turn_id)| {
                (status != "error" && active_turn_id.is_some())
                    || status == "starting"
                    || status == "running"
            })
            .unwrap_or(false);
    if in_flight {
        return Ok(Some("Target thread has an active turn.".to_string()));
    }
    if pending_approval_count > 0 {
        return Ok(Some(
            "Target thread has a pending approval request.".to_string(),
        ));
    }
    if pending_user_input_count > 0 {
        return Ok(Some(
            "Target thread has a pending user-input request.".to_string(),
        ));
    }
    if let Some((turn_id, _, completed_at)) = &latest_turn
        && let Some(completed_at) = completed_at
            .as_deref()
            .filter(|value| !value.is_empty())
        && definition.heartbeat_cooldown_seconds > 0
        && let (Some(completed_at_ms), Some(now_ms)) = (
            parse_iso_ms_opt(completed_at),
            parse_iso_ms_opt(now),
        )
        && now_ms - completed_at_ms < definition.heartbeat_cooldown_seconds * 1_000
    {
        let own_latest_run_turn: Option<Option<String>> = conn
            .query_row(
                "SELECT turn_id FROM automation_runs \
                 WHERE automation_id = ?1 AND finished_at IS NOT NULL \
                 ORDER BY finished_at DESC, run_id DESC LIMIT 1",
                params![definition.id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| err(format!("Failed to load the automation's latest run. {e}")))?;
        let latest_turn_is_own_run = own_latest_run_turn
            .flatten()
            .as_deref()
            == Some(turn_id.as_str());
        if !latest_turn_is_own_run {
            return Ok(Some(format!(
                "Target thread is inside its {}-second activity cooldown.",
                definition.heartbeat_cooldown_seconds
            )));
        }
    }
    Ok(None)
}

fn model_selection_for_definition(definition: &AutomationDefinitionData) -> Value {
    let mut model_selection = definition.model_selection.clone();
    if !model_selection.is_object() {
        return crate::orchestration_engine::default_model_selection();
    }
    if model_selection.get("instanceId").is_none()
        && let Some(provider) = model_selection
            .get("provider")
            .and_then(Value::as_str)
            .map(str::to_string)
    {
        model_selection["instanceId"] = json!(provider);
    }
    model_selection
}

pub(crate) fn make_permission_snapshot(definition: &AutomationDefinitionData, now: &str) -> Value {
    let model_selection = model_selection_for_definition(definition);
    let provider = model_selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let mut capabilities = vec![json!("send-turn")];
    if definition.worktree_mode != "local" {
        capabilities.push(json!("create-worktree"));
    }
    if definition.runtime_mode == "full-access" {
        capabilities.push(json!("full-access"));
    }
    let worktree_mode = if definition.worktree_mode.is_empty() {
        "auto"
    } else {
        definition.worktree_mode.as_str()
    };
    json!({
        "provider": provider,
        "modelSelection": model_selection,
        "completionPolicyVersion": definition.completion_policy_version,
        "iterationNumber": definition.iteration_count + 1,
        "runtimeMode": definition.runtime_mode,
        "interactionMode": definition.interaction_mode,
        "worktreeMode": worktree_mode,
        "allowedCapabilities": capabilities,
        "createdAt": now,
    })
}

fn unresolved_automation_model_selection(definition: &AutomationDefinitionData) -> bool {
    definition
        .model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .is_some_and(crate::provider_instances::is_unresolved_automation_instance_id)
}

fn provider_display_name(provider: &str) -> &str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "devin" => "Devin",
        "devinCloud" => "Devin Cloud",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "droid" => "Droid",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "copilot" => "Copilot",
        "omp" => "Oh My Pi",
        "commandcode" => "Command Code",
        "acp" => "ACP",
        other => other,
    }
}

pub(crate) fn provider_instance_unavailable_reason(
    settings: &Value,
    instance_id: &str,
) -> Option<String> {
    let instance = crate::provider_instances::resolve_instance(settings, Some(instance_id), None);
    let Some(instance) = instance else {
        return Some(format!(
            "Provider instance '{instance_id}' is not configured."
        ));
    };
    if instance.enabled {
        return None;
    }
    if instance.instance_id == instance.driver {
        Some(format!(
            "{} is disabled in Settings > Providers.",
            provider_display_name(&instance.driver)
        ))
    } else {
        Some(format!(
            "Provider instance '{}' is disabled in Synara settings.",
            instance.display_name
        ))
    }
}

pub(crate) fn provider_disabled_reason_with_settings(
    definition: &AutomationDefinitionData,
    settings: &Value,
) -> Option<String> {
    let model_selection = &definition.model_selection;
    let provider = model_selection
        .get("provider")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("codex");
    let instance_id = model_selection
        .get("instanceId")
        .and_then(Value::as_str)
        .unwrap_or(provider);
    provider_instance_unavailable_reason(settings, instance_id)
}

pub(crate) fn provider_disabled_reason(definition: &AutomationDefinitionData) -> Option<String> {
    let settings = crate::server_settings::current();
    provider_disabled_reason_with_settings(definition, &settings)
}

/// Upstream `restartExhaustedBoundedDefinition`: a manual run on an exhausted
/// bounded loop restarts the loop, preserving failure-disabled definitions.
/// The durable restart publishes its sanitized definition after the write and
/// before the manual claim, matching upstream's `definition-upserted` ordering.
pub(crate) fn restart_exhausted_bounded_definition(
    conn: &Connection,
    definition: &AutomationDefinitionData,
    now: &str,
) -> Result<AutomationDefinitionData, WsErr> {
    let Some(max_iterations) = definition.max_iterations else {
        return Ok(definition.clone());
    };
    if definition.iteration_count < max_iterations
        || definition.disabled_reason.as_deref() == Some("failures")
    {
        return Ok(definition.clone());
    }
    let schedule_type = definition
        .schedule
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let computed_next_run_at = if matches!(schedule_type, "manual" | "project-event") {
        None
    } else {
        let schedule_install_salt = get_or_create_install_salt(conn, now)?;
        crate::automation_schedule::compute_next_run_at_after(
            &definition.schedule,
            now,
            now,
            Some((&schedule_install_salt, &definition.id)),
        )
        .ok()
        .flatten()
    };
    let can_become_enabled = if matches!(schedule_type, "manual" | "project-event")
        || computed_next_run_at.is_some()
    {
        validate_schedule_policy(
            &definition.schedule,
            true,
            definition.max_iterations,
            definition.minimum_interval_seconds,
            &definition.acknowledged_risks,
            now,
        )
        .is_ok()
    } else {
        false
    };
    let enabled = can_become_enabled;
    let next_run_at = if enabled {
        computed_next_run_at
    } else {
        None
    };
    let changed = conn
        .execute(
            "UPDATE automation_definitions \
             SET enabled = ?2, iteration_count = 0, \
                 consecutive_failure_count = CASE WHEN ?2 = 1 THEN 0 ELSE consecutive_failure_count END, \
                 disabled_reason = CASE WHEN ?2 = 1 THEN NULL ELSE disabled_reason END, \
                 disabled_at = CASE WHEN ?2 = 1 THEN NULL ELSE disabled_at END, \
                 next_run_at = ?3, updated_at = ?4 \
             WHERE automation_id = ?1",
            params![
                definition.id,
                if enabled { 1 } else { 0 },
                next_run_at,
                now
            ],
        )
        .map_err(|e| err(format!("Failed to restart automation loop. {e}")))?;
    if changed > 0 {
        publish_definition_upserted_for_id(conn, &definition.id);
    }
    let mut restarted = definition.clone();
    restarted.enabled = enabled;
    restarted.iteration_count = 0;
    restarted.next_run_at = next_run_at;
    restarted.updated_at = now.to_string();
    if enabled {
        restarted.consecutive_failure_count = 0;
        restarted.disabled_reason = None;
        restarted.disabled_at = None;
    }
    Ok(restarted)
}

pub(crate) fn list_active_runs_for_definition(
    conn: &Connection,
    automation_id: &str,
) -> Result<Vec<Value>, WsErr> {
    let mut out = Vec::new();
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {RUN_COLS} FROM automation_runs \
             WHERE automation_id = ?1 \
               AND status IN ('pending', 'claimed', 'running', 'waiting-for-approval') \
             ORDER BY created_at ASC, run_id ASC"
        ))
        .map_err(|e| err(format!("Failed to load pending automation runs. {e}")))?;
    let rows = stmt
        .query_map(params![automation_id], |row| {
            Ok(Value::Object(run_from_row(row)))
        })
        .map_err(|e| err(format!("Failed to load pending automation runs. {e}")))?;
    for row in rows {
        out.push(row.map_err(|e| err(e.to_string()))?);
    }
    Ok(out)
}

/// Transactional `claimPendingRun` for manual runs: inserts the durable run
/// row and consumes one iteration if the definition is still runnable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn claim_manual_pending_run(
    conn: &Connection,
    definition: &AutomationDefinitionData,
    now: &str,
    deferred_until: Option<&str>,
    thread_id_override: Option<Option<&str>>,
) -> Result<Option<Value>, WsErr> {
    let run_id = crate::orchestration_engine::uuid_v4();
    let continuation_thread_id = continuation_thread_id(definition);
    let thread_id: Option<String> = match thread_id_override {
        Some(override_value) => override_value.map(str::to_string),
        None => match &continuation_thread_id {
            None => Some(format!("{run_id}-thread")),
            Some(thread_id) => {
                if deferred_until.is_some() {
                    None
                } else {
                    Some(thread_id.clone())
                }
            }
        },
    };
    let thread_create_command_id = if continuation_thread_id.is_none() {
        Some(format!("{run_id}-thread-create"))
    } else {
        None
    };
    let turn_start_command_id = format!("{run_id}-turn-start");
    let message_id = format!("{run_id}-message");
    let permission_snapshot = make_permission_snapshot(definition, now).to_string();
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| err(format!("Failed to claim automation run. {e}")))?;
    let inserted = tx
        .execute(
            "INSERT OR IGNORE INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, \
              scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at, \
              started_at, finished_at, thread_create_command_id, turn_start_command_id, \
              message_id, error, result_json, permission_snapshot_json, created_at, updated_at) \
             SELECT ?1, ?2, ?3, ?4, NULL, 'manual', 'pending', ?5, ?6, NULL, NULL, NULL, \
                    NULL, NULL, ?7, ?8, ?9, NULL, NULL, ?10, ?11, ?11 \
             WHERE ?4 IS NULL OR NOT EXISTS ( \
               SELECT 1 FROM automation_runs \
               WHERE thread_id = ?4 \
                 AND status IN ('pending', 'claimed', 'running', 'waiting-for-approval') \
             )",
            params![
                run_id,
                definition.id,
                definition.project_id,
                thread_id,
                now,
                deferred_until,
                thread_create_command_id,
                turn_start_command_id,
                message_id,
                permission_snapshot,
                now,
            ],
        )
        .map_err(|e| err(format!("Failed to claim automation run. {e}")))?;
    if inserted == 0 {
        tx.rollback().ok();
        return Ok(None);
    }
    let updated = tx
        .execute(
            "UPDATE automation_definitions \
             SET iteration_count = iteration_count + 1, updated_at = ?2 \
             WHERE automation_id = ?1 \
               AND archived_at IS NULL \
               AND (max_iterations IS NULL OR iteration_count < max_iterations)",
            params![definition.id, now],
        )
        .map_err(|e| err(format!("Failed to claim automation run. {e}")))?;
    if updated != 1 {
        tx.rollback().ok();
        return Ok(None);
    }
    tx.commit()
        .map_err(|e| err(format!("Failed to claim automation run. {e}")))?;
    let run = load_run(conn, &run_id)?;
    publish_run_upserted(&run);
    Ok(Some(run))
}

pub(crate) fn run_now_on(
    conn: &Connection,
    automation_id: &str,
    now: &str,
) -> Result<Value, WsErr> {
    let definition = load_definition_data(conn, automation_id)?
        .ok_or_else(|| err("Automation was not found."))?;
    if definition.archived_at.is_some() {
        return Err(err("Automation has been deleted."));
    }
    if definition.proposal_state.as_deref() == Some("pending") {
        return Err(err(
            "Pending automation proposals must be accepted before they can run.",
        ));
    }
    if unresolved_automation_model_selection(&definition) {
        return Err(err(
            "Automation uses an unresolved legacy provider account. Select a configured provider account before enabling or running it.",
        ));
    }
    if !definition.enabled && definition.disabled_reason.as_deref() == Some("failures") {
        return Err(err("Re-enable the automation before running it again."));
    }
    if let Some(reason) = provider_disabled_reason(&definition) {
        return Err(err(format!("Automation is paused because {reason}")));
    }
    let has_target_thread = definition
        .target_thread_id
        .as_deref()
        .is_some_and(|thread_id| !thread_id.is_empty());
    if automation_requires_target_thread(&definition.mode) && !has_target_thread {
        return Err(err(
            "Heartbeat automation has no target thread to continue.",
        ));
    }
    let continuation_thread_id = continuation_thread_id(&definition);
    let heartbeat_run_state = match &continuation_thread_id {
        Some(thread_id) => Some(heartbeat_thread_run_state(conn, thread_id)?),
        None => None,
    };
    let runnable_definition = restart_exhausted_bounded_definition(conn, &definition, now)?;
    if let Some(_continuation_thread_id) = &continuation_thread_id {
        let eligibility_reason = match heartbeat_run_state {
            Some((active_runs, _)) if active_runs > 0 => {
                Some("Target thread has an active automation run.".to_string())
            }
            Some((_, pending_completion_evaluations)) if pending_completion_evaluations > 0 => {
                Some("Target thread has a pending automation stop evaluation.".to_string())
            }
            _ => continuation_eligibility(conn, &runnable_definition, now)?,
        };
        if eligibility_reason.is_some() {
            let active_runs = list_active_runs_for_definition(conn, &runnable_definition.id)?;
            if let Some(pending_run) = active_runs.iter().find(|run| {
                matches!(
                    run.get("status").and_then(Value::as_str),
                    Some("pending" | "claimed")
                )
            }) {
                return Ok(json!({ "run": pending_run.clone() }));
            }
            let (_expired, deferred_until) = heartbeat_defer_state(now, now);
            let deferred_run = claim_manual_pending_run(
                conn,
                &runnable_definition,
                now,
                Some(&deferred_until),
                Some(None),
            )?;
            let Some(run) = deferred_run else {
                return Err(err(
                    "Automation run capacity or iteration limit was reached.",
                ));
            };
            return Ok(json!({ "run": run }));
        }
    }
    let claimed_run = claim_manual_pending_run(conn, &runnable_definition, now, None, None)?;
    let Some(run) = claimed_run else {
        return Err(err(
            "Automation run capacity or iteration limit was reached.",
        ));
    };
    Ok(json!({ "run": run }))
}

fn run_now(payload: &Value) -> Result<Value, WsErr> {
    let id = payload["automationId"].as_str().unwrap_or_default();
    let conn = open_state_rw().map_err(|_| err("Failed to run automation."))?;
    run_now_on(&conn, id, &crate::todo::iso_now_ms())
}

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "automation.list"
            | "automation.getMemory"
            | "automation.markRunRead"
            | "automation.archiveRun"
            | "automation.cancelRun"
            | "automation.delete"
            | "automation.create"
            | "automation.update"
            | "automation.resolveProposal"
            | "automation.runNow"
    )
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "automation.list" => list_result(payload),
        "automation.create" => create(payload),
        "automation.update" => update(payload),
        "automation.resolveProposal" => resolve_proposal(payload),
        "automation.runNow" => run_now(payload),
        "automation.getMemory" => {
            let id = payload
                .get("automationId")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .ok_or_else(|| err("Failed to load automation memory."))?;
            with_state_copy("Failed to load automation memory.", |conn| {
                conn.query_row(
                    "SELECT automation_id, content, updated_at FROM automation_memory \
                     WHERE automation_id = ?1",
                    params![id],
                    |r| {
                        Ok(json!({
                            "automationId": r.get::<_, String>(0).unwrap_or_default(),
                            "content": r.get::<_, String>(1).unwrap_or_default(),
                            "updatedAt": r.get::<_, String>(2).unwrap_or_default(),
                        }))
                    },
                )
                .optional()
                .map_err(|_| err("Failed to load automation memory."))
                .map(|m| m.unwrap_or(Value::Null))
            })
        }
        "automation.markRunRead" | "automation.archiveRun" => {
            if !no_upstream() {
                return Err(err("automation writes require SYNARA_NO_UPSTREAM."));
            }
            let conn = open_state_rw().map_err(|_| err("Failed to update automation run."))?;
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("Failed to update automation run."))?;
            let now = iso_now();
            let run = if tag == "automation.markRunRead" {
                let unread = payload
                    .get("unread")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                mark_run_read_on(&conn, run_id, unread, &now)?
            } else {
                let archived = payload
                    .get("archived")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                archive_run_on(&conn, run_id, archived, &now)?
            };
            Ok(json!({ "run": run }))
        }
        "automation.cancelRun" => {
            if !no_upstream() {
                return Err(err("automation writes require SYNARA_NO_UPSTREAM."));
            }
            let conn = open_state_rw().map_err(|_| err("Failed to cancel automation run."))?;
            let run_id = payload
                .get("runId")
                .and_then(|v| v.as_str())
                .ok_or_else(|| err("Failed to cancel automation run."))?;
            let now = iso_now();
            let run = cancel_run_on(&conn, run_id, &now)?;
            Ok(json!({ "run": run }))
        }
        "automation.delete" => delete(payload),
        _ => Err(err(format!("unsupported method {tag}"))),
    }
}

/// Snapshot payload for `automation.subscribe` — same shape as `automation.list`
/// plus the stream event wrapper.
pub fn snapshot_event(project_id: Option<&str>, include_archived: bool) -> Result<Value, WsErr> {
    with_state_copy("Failed to list automations.", |conn| {
        let definitions = list_definitions(conn, project_id, include_archived)?
            .iter()
            .map(sanitize_definition_for_stream)
            .collect::<Vec<_>>();
        let runs = list_runs(conn, project_id, include_archived)?
            .iter()
            .map(sanitize_run_for_stream)
            .collect::<Vec<_>>();
        Ok(json!({
            "type": "snapshot",
            "definitions": definitions,
            "runs": runs,
            "memories": list_memories(conn),
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CancelStateDir {
        _guard: std::sync::MutexGuard<'static, ()>,
        home: std::path::PathBuf,
        previous_home: Option<String>,
    }

    impl CancelStateDir {
        fn new(tag: &str) -> Self {
            let guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous_home = std::env::var("SYNARA_HOME").ok();
            let home = std::env::temp_dir().join(format!(
                "synara-automation-cancel-{}-{tag}-{}",
                std::process::id(),
                crate::orchestration_engine::uuid_v4()
            ));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            unsafe {
                std::env::set_var("SYNARA_HOME", &home);
            }
            crate::migrations::run_state_migrations()
                .map_err(|error| error.0)
                .unwrap();
            Self {
                _guard: guard,
                home,
                previous_home,
            }
        }

        fn conn(&self) -> Connection {
            crate::orchestration_engine::open_state_rw()
                .map_err(|error| error.0)
                .unwrap()
        }
    }

    impl Drop for CancelStateDir {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(value) => unsafe {
                    std::env::set_var("SYNARA_HOME", value);
                },
                None => unsafe {
                    std::env::remove_var("SYNARA_HOME");
                },
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE automation_definitions (
                automation_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, source_thread_id TEXT,
                name TEXT NOT NULL, prompt TEXT NOT NULL, schedule_json TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1, next_run_at TEXT,
                model_selection_json TEXT, provider_options_json TEXT,
                runtime_mode TEXT NOT NULL DEFAULT 'approval-required',
                interaction_mode TEXT NOT NULL DEFAULT 'default',
                worktree_mode TEXT NOT NULL DEFAULT 'local',
                mode TEXT NOT NULL DEFAULT 'standalone', target_thread_id TEXT,
                proposal_state TEXT, heartbeat_cooldown_seconds INTEGER NOT NULL DEFAULT 60,
                notification_policy TEXT, max_iterations INTEGER,
                stop_after_consecutive_failures INTEGER, stop_on_error INTEGER,
                consecutive_failure_count INTEGER NOT NULL DEFAULT 0,
                disabled_reason TEXT, disabled_at TEXT,
                completion_policy_json TEXT NOT NULL DEFAULT '{\"type\":\"none\"}',
                completion_policy_version INTEGER NOT NULL DEFAULT 0,
                completion_policy_updated_at TEXT,
                minimum_interval_seconds INTEGER NOT NULL DEFAULT 60,
                max_runtime_seconds INTEGER,
                retry_policy_json TEXT NOT NULL DEFAULT '{\"type\":\"none\"}',
                misfire_policy TEXT NOT NULL DEFAULT 'coalesce',
                acknowledged_risks_json TEXT NOT NULL DEFAULT '[]',
                iteration_count INTEGER NOT NULL DEFAULT 0,
                managed_by_project INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL, archived_at TEXT
            );
            CREATE TABLE automation_runs (
                run_id TEXT PRIMARY KEY, automation_id TEXT NOT NULL, project_id TEXT NOT NULL,
                thread_id TEXT, turn_id TEXT, trigger_type TEXT NOT NULL, status TEXT NOT NULL,
                scheduled_for TEXT NOT NULL, deferred_until TEXT, claimed_by TEXT, claimed_at TEXT,
                lease_expires_at TEXT, started_at TEXT, finished_at TEXT,
                thread_create_command_id TEXT, turn_start_command_id TEXT, message_id TEXT,
                error TEXT, result_json TEXT, permission_snapshot_json TEXT NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY, deleted_at TEXT,
                pending_approval_count INTEGER NOT NULL DEFAULT 0,
                pending_user_input_count INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE projection_thread_sessions (
                thread_id TEXT PRIMARY KEY, status TEXT NOT NULL, active_turn_id TEXT
            );
            CREATE TABLE projection_turns (
                row_id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL, turn_id TEXT,
                pending_message_id TEXT, assistant_message_id TEXT, state TEXT NOT NULL,
                requested_at TEXT NOT NULL, started_at TEXT, completed_at TEXT
            );
            CREATE TABLE automation_pending_completion_evaluations (
                run_id TEXT PRIMARY KEY, automation_id TEXT, thread_id TEXT, finished_at TEXT
            );
            CREATE TABLE automation_settings (
                setting_key TEXT PRIMARY KEY, setting_value TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, deleted_at TEXT
            );",
        )
        .unwrap();
        conn
    }

    fn insert_definition(
        conn: &Connection,
        id: &str,
        mode: &str,
        target_thread_id: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO automation_definitions \
             (automation_id, project_id, name, prompt, schedule_json, enabled, next_run_at, \
              model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
              target_thread_id, heartbeat_cooldown_seconds, minimum_interval_seconds, \
              stop_after_consecutive_failures, acknowledged_risks_json, created_at, updated_at) \
             VALUES (?1, 'project-1', 'Test automation', 'check status', '{\"type\":\"manual\"}', \
                     1, NULL, '{\"provider\":\"codex\",\"instanceId\":\"codex\",\"model\":\"gpt-5-codex\"}', \
                     'approval-required', 'default', 'local', ?2, ?3, 60, 60, 3, '[]', \
                     '2026-06-16T09:00:00.000Z', '2026-06-16T09:00:00.000Z')",
            params![id, mode, target_thread_id],
        )
        .unwrap();
    }

    fn insert_thread(conn: &Connection, thread_id: &str) {
        conn.execute(
            "INSERT INTO projection_threads (thread_id) VALUES (?1)",
            params![thread_id],
        )
        .unwrap();
    }

    fn insert_active_run(
        conn: &Connection,
        run_id: &str,
        automation_id: &str,
        thread_id: Option<&str>,
        status: &str,
        trigger_type: &str,
        now: &str,
    ) {
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, trigger_type, status, scheduled_for, \
              permission_snapshot_json, created_at, updated_at) \
             VALUES (?1, ?2, 'project-1', ?3, ?4, ?5, ?6, '{}', ?6, ?6)",
            params![run_id, automation_id, thread_id, trigger_type, status, now],
        )
        .unwrap();
    }

    #[test]
    fn run_now_heartbeat_defers_active_thread_and_coalesces_onto_pending() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_thread(&conn, "target-thread");
        insert_definition(&conn, "auto-heartbeat", "heartbeat", Some("target-thread"));
        insert_active_run(
            &conn,
            "run-running",
            "auto-heartbeat",
            Some("target-thread"),
            "running",
            "manual",
            now,
        );

        let first = run_now_on(&conn, "auto-heartbeat", now).unwrap();
        let run = first["run"].as_object().unwrap();
        assert_eq!(run["status"], json!("pending"));
        assert_eq!(run["trigger"], json!({"type": "manual"}));
        assert_eq!(run["threadId"], Value::Null);
        assert_eq!(
            run["deferredUntil"],
            json!(crate::todo::iso_from_ms(
                parse_iso_ms_opt(now).unwrap() + HEARTBEAT_DEFER_RETRY_MS
            ))
        );
        assert_eq!(
            run["permissionSnapshot"]["iterationNumber"],
            json!(1)
        );
        assert_ne!(run["id"], json!("run-running"));

        let second = run_now_on(&conn, "auto-heartbeat", now).unwrap();
        assert_eq!(second["run"]["id"], first["run"]["id"]);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs WHERE automation_id = 'auto-heartbeat'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn run_now_defers_when_target_thread_has_pending_stop_evaluation() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_thread(&conn, "target-pending-eval");
        insert_definition(&conn, "auto-eval", "heartbeat", Some("target-pending-eval"));
        conn.execute(
            "INSERT INTO automation_pending_completion_evaluations \
             (run_id, automation_id, thread_id, finished_at) \
             VALUES ('run-old', 'other-auto', 'target-pending-eval', ?1)",
            params![now],
        )
        .unwrap();

        let result = run_now_on(&conn, "auto-eval", now).unwrap();
        assert_eq!(result["run"]["status"], json!("pending"));
        assert!(result["run"]["deferredUntil"].as_str().is_some());
    }

    #[test]
    fn continuation_eligibility_matches_upstream_reasons() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_thread(&conn, "thread-busy");
        insert_definition(&conn, "auto-busy", "heartbeat", Some("thread-busy"));
        let def = load_definition_data(&conn, "auto-busy").unwrap().unwrap();
        assert_eq!(continuation_eligibility(&conn, &def, now).unwrap(), None);
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, started_at, completed_at) \
             VALUES ('thread-busy', 'turn-1', 'running', ?1, ?1, NULL)",
            params![now],
        )
        .unwrap();
        assert_eq!(
            continuation_eligibility(&conn, &def, now).unwrap().as_deref(),
            Some("Target thread has an active turn.")
        );

        insert_thread(&conn, "thread-approval");
        insert_definition(&conn, "auto-approval", "heartbeat", Some("thread-approval"));
        conn.execute(
            "UPDATE projection_threads SET pending_approval_count = 1 WHERE thread_id = 'thread-approval'",
            [],
        )
        .unwrap();
        let approval = load_definition_data(&conn, "auto-approval")
            .unwrap()
            .unwrap();
        assert_eq!(
            continuation_eligibility(&conn, &approval, now)
                .unwrap()
                .as_deref(),
            Some("Target thread has a pending approval request.")
        );

        insert_thread(&conn, "thread-input");
        insert_definition(&conn, "auto-input", "heartbeat", Some("thread-input"));
        conn.execute(
            "UPDATE projection_threads SET pending_user_input_count = 1 WHERE thread_id = 'thread-input'",
            [],
        )
        .unwrap();
        let input = load_definition_data(&conn, "auto-input").unwrap().unwrap();
        assert_eq!(
            continuation_eligibility(&conn, &input, now)
                .unwrap()
                .as_deref(),
            Some("Target thread has a pending user-input request.")
        );

        insert_thread(&conn, "thread-cooldown");
        insert_definition(&conn, "auto-cooldown", "heartbeat", Some("thread-cooldown"));
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, state, requested_at, started_at, completed_at) \
             VALUES ('thread-cooldown', 'turn-completed', 'completed', ?1, ?1, ?1)",
            params![now],
        )
        .unwrap();
        insert_active_run(
            &conn,
            "run-finished",
            "auto-cooldown",
            Some("thread-cooldown"),
            "succeeded",
            "manual",
            now,
        );
        conn.execute(
            "UPDATE automation_runs SET turn_id = 'turn-other', finished_at = ?1 WHERE run_id = 'run-finished'",
            params![now],
        )
        .unwrap();
        let cooldown = load_definition_data(&conn, "auto-cooldown")
            .unwrap()
            .unwrap();
        assert_eq!(
            continuation_eligibility(&conn, &cooldown, now)
                .unwrap()
                .as_deref(),
            Some("Target thread is inside its 60-second activity cooldown.")
        );
        conn.execute(
            "UPDATE automation_runs SET turn_id = 'turn-completed' WHERE run_id = 'run-finished'",
            [],
        )
        .unwrap();
        assert_eq!(continuation_eligibility(&conn, &cooldown, now).unwrap(), None);

        insert_definition(&conn, "auto-missing", "heartbeat", Some("missing-thread"));
        let missing = load_definition_data(&conn, "auto-missing").unwrap().unwrap();
        assert_eq!(
            continuation_eligibility(&conn, &missing, now)
                .unwrap()
                .as_deref(),
            Some("Heartbeat target thread was not found.")
        );
    }

    #[test]
    fn run_now_dedicated_without_target_creates_planned_iteration_envelope() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-dedicated", "dedicated", None);
        let result = run_now_on(&conn, "auto-dedicated", now).unwrap();
        let run = result["run"].as_object().unwrap();
        let run_id = run["id"].as_str().unwrap();
        assert_eq!(run["status"], json!("pending"));
        assert_eq!(run["deferredUntil"], Value::Null);
        assert_eq!(run["threadId"], json!(format!("{run_id}-thread")));
        assert_eq!(
            run["threadCreateCommandId"],
            json!(format!("{run_id}-thread-create"))
        );
        assert_eq!(run["permissionSnapshot"]["iterationNumber"], json!(1));
        assert_eq!(
            run["permissionSnapshot"]["allowedCapabilities"],
            json!(["send-turn"])
        );
        let iteration_count: i64 = conn
            .query_row(
                "SELECT iteration_count FROM automation_definitions WHERE automation_id = 'auto-dedicated'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(iteration_count, 1);
    }

    #[test]
    fn run_now_reports_exact_validation_errors() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let missing = run_now_on(&conn, "nope", now).unwrap_err();
        assert_eq!(missing.0, "Automation was not found.");

        insert_definition(&conn, "auto-archived", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET archived_at = ?1 WHERE automation_id = 'auto-archived'",
            params![now],
        )
        .unwrap();
        assert_eq!(
            run_now_on(&conn, "auto-archived", now).unwrap_err().0,
            "Automation has been deleted."
        );

        insert_definition(&conn, "auto-proposal", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET proposal_state = 'pending' WHERE automation_id = 'auto-proposal'",
            [],
        )
        .unwrap();
        assert_eq!(
            run_now_on(&conn, "auto-proposal", now).unwrap_err().0,
            "Pending automation proposals must be accepted before they can run."
        );

        insert_definition(&conn, "auto-legacy", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET model_selection_json = '{\"provider\":\"codex\",\"instanceId\":\"synara_unresolved_automation_codex\",\"model\":\"legacy\"}' WHERE automation_id = 'auto-legacy'",
            [],
        )
        .unwrap();
        assert!(run_now_on(&conn, "auto-legacy", now)
            .unwrap_err()
            .0
            .contains("unresolved legacy provider account"));

        insert_definition(&conn, "auto-failures", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET enabled = 0, disabled_reason = 'failures' WHERE automation_id = 'auto-failures'",
            [],
        )
        .unwrap();
        assert_eq!(
            run_now_on(&conn, "auto-failures", now).unwrap_err().0,
            "Re-enable the automation before running it again."
        );

        insert_definition(&conn, "auto-no-target", "heartbeat", None);
        assert_eq!(
            run_now_on(&conn, "auto-no-target", now).unwrap_err().0,
            "Heartbeat automation has no target thread to continue."
        );
    }

    #[test]
    fn run_now_restarts_an_exhausted_bounded_loop_before_claiming() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-bounded", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":3600}', \
                 max_iterations = 1, iteration_count = 1, enabled = 0, \
                 disabled_reason = 'max-iterations', disabled_at = '2026-06-16T09:30:00.000Z', \
                 next_run_at = NULL \
             WHERE automation_id = 'auto-bounded'",
            [],
        )
        .unwrap();
        let result = run_now_on(&conn, "auto-bounded", now).unwrap();
        assert_eq!(result["run"]["status"], json!("pending"));
        assert_eq!(result["run"]["permissionSnapshot"]["iterationNumber"], json!(1));
        let (enabled, disabled_reason, iteration_count, next_run_at): (
            i64,
            Option<String>,
            i64,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT enabled, disabled_reason, iteration_count, next_run_at \
                 FROM automation_definitions WHERE automation_id = 'auto-bounded'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(enabled, 1);
        assert_eq!(disabled_reason, None);
        assert_eq!(iteration_count, 1);
        assert_eq!(next_run_at.as_deref(), Some("2026-06-16T11:00:00.000Z"));
    }

    #[test]
    fn run_now_restart_publishes_sanitized_definition_before_claiming_run() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-restart-pub", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":3600}', \
                 max_iterations = 1, iteration_count = 1, enabled = 0, \
                 disabled_reason = 'max-iterations', disabled_at = '2026-06-16T09:30:00.000Z', \
                 next_run_at = NULL, \
                 provider_options_json = '{\"codex\":{\"apiKey\":\"restart-secret\"}}' \
             WHERE automation_id = 'auto-restart-pub'",
            [],
        )
        .unwrap();
        let mut receiver = subscribe_events();

        let result = run_now_on(&conn, "auto-restart-pub", now).unwrap();
        assert_eq!(result["run"]["status"], json!("pending"));
        assert_eq!(
            result["run"]["permissionSnapshot"]["iterationNumber"],
            json!(1)
        );

        let events = events_for_automation(&mut receiver, "auto-restart-pub");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], json!("definition-upserted"));
        assert_eq!(events[0]["definition"]["id"], json!("auto-restart-pub"));
        assert_eq!(events[0]["definition"]["enabled"], json!(true));
        assert_eq!(events[0]["definition"]["iterationCount"], json!(0));
        assert_eq!(events[0]["definition"]["disabledReason"], Value::Null);
        assert_eq!(
            events[0]["definition"]["nextRunAt"],
            json!("2026-06-16T11:00:00.000Z")
        );
        assert!(
            events[0]["definition"].get("providerOptions").is_none(),
            "restart publication must strip provider options"
        );
        assert_eq!(events[1]["type"], json!("run-upserted"));
        assert_eq!(
            events[1]["run"]["permissionSnapshot"]["iterationNumber"],
            json!(1)
        );

        let stored_provider_options: String = conn
            .query_row(
                "SELECT provider_options_json FROM automation_definitions \
                 WHERE automation_id = 'auto-restart-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored_provider_options.contains("restart-secret"));
        let iteration_count: i64 = conn
            .query_row(
                "SELECT iteration_count FROM automation_definitions \
                 WHERE automation_id = 'auto-restart-pub'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(iteration_count, 1);
    }

    #[test]
    fn run_now_restart_preserves_disabled_state_when_policy_blocks_enable() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-restart-blocked", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":15}', \
                 acknowledged_risks_json = '[\"fast-interval\",\"local-checkout\"]', \
                 max_iterations = 25, iteration_count = 25, enabled = 0, \
                 disabled_reason = 'max-iterations', disabled_at = '2026-06-16T09:30:00.000Z', \
                 next_run_at = NULL \
             WHERE automation_id = 'auto-restart-blocked'",
            [],
        )
        .unwrap();
        let mut receiver = subscribe_events();

        let result = run_now_on(&conn, "auto-restart-blocked", now).unwrap();
        assert_eq!(result["run"]["status"], json!("pending"));

        let events = events_for_automation(&mut receiver, "auto-restart-blocked");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], json!("definition-upserted"));
        assert_eq!(events[0]["definition"]["enabled"], json!(false));
        assert_eq!(events[0]["definition"]["iterationCount"], json!(0));
        assert_eq!(
            events[0]["definition"]["disabledReason"],
            json!("max-iterations")
        );
        assert_eq!(
            events[0]["definition"]["disabledAt"],
            json!("2026-06-16T09:30:00.000Z")
        );
        assert_eq!(events[0]["definition"]["nextRunAt"], Value::Null);
        assert_eq!(events[0]["definition"]["maxIterations"], json!(25));
        assert_eq!(events[1]["type"], json!("run-upserted"));

        let (enabled, iteration_count, disabled_reason, disabled_at, next_run_at): (
            i64,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT enabled, iteration_count, disabled_reason, disabled_at, next_run_at \
                 FROM automation_definitions WHERE automation_id = 'auto-restart-blocked'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(enabled, 0);
        assert_eq!(iteration_count, 1);
        assert_eq!(disabled_reason.as_deref(), Some("max-iterations"));
        assert_eq!(disabled_at.as_deref(), Some("2026-06-16T09:30:00.000Z"));
        assert_eq!(next_run_at, None);
    }

    #[test]
    fn run_now_below_iteration_cap_publishes_only_run_upserted() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-no-restart", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 3, iteration_count = 0 \
             WHERE automation_id = 'auto-no-restart'",
            [],
        )
        .unwrap();
        let mut receiver = subscribe_events();

        let result = run_now_on(&conn, "auto-no-restart", now).unwrap();
        let events = events_for_automation(&mut receiver, "auto-no-restart");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], json!("run-upserted"));
        assert_eq!(
            events[0]["run"]["id"],
            json!(result["run"]["id"].as_str().unwrap())
        );
    }

    #[test]
    fn run_now_coalesced_pending_run_publishes_no_new_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_thread(&conn, "coalesce-thread");
        insert_definition(&conn, "auto-coalesce-pub", "heartbeat", Some("coalesce-thread"));
        insert_active_run(
            &conn,
            "run-coalesce-active",
            "auto-coalesce-pub",
            Some("coalesce-thread"),
            "running",
            "manual",
            now,
        );
        let mut receiver = subscribe_events();

        let first = run_now_on(&conn, "auto-coalesce-pub", now).unwrap();
        let first_events = events_for_automation(&mut receiver, "auto-coalesce-pub");
        assert_eq!(first_events.len(), 1);
        assert_eq!(first_events[0]["type"], json!("run-upserted"));

        let second = run_now_on(&conn, "auto-coalesce-pub", now).unwrap();
        assert_eq!(second["run"]["id"], first["run"]["id"]);
        let second_events = events_for_automation(&mut receiver, "auto-coalesce-pub");
        assert!(
            second_events.is_empty(),
            "coalescing onto an already pending run is a no-op and must not publish"
        );
    }

    #[test]
    fn run_now_restart_write_failure_publishes_no_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-restart-readonly", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 1, iteration_count = 1, enabled = 0, \
                 disabled_reason = 'max-iterations' \
             WHERE automation_id = 'auto-restart-readonly'",
            [],
        )
        .unwrap();
        let mut receiver = subscribe_events();
        conn.execute_batch("PRAGMA query_only = ON").unwrap();

        let error = run_now_on(&conn, "auto-restart-readonly", now).unwrap_err();
        assert!(error.0.starts_with("Failed to restart automation loop."));
        let events = events_for_automation(&mut receiver, "auto-restart-readonly");
        assert!(
            events.is_empty(),
            "failed restart write must not publish definition or run events"
        );
    }

    #[test]
    fn run_now_failure_disabled_exhausted_definition_rejects_without_events() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-failures-exhausted", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 1, iteration_count = 1, enabled = 0, \
                 disabled_reason = 'failures', disabled_at = '2026-06-16T09:30:00.000Z' \
             WHERE automation_id = 'auto-failures-exhausted'",
            [],
        )
        .unwrap();
        let mut receiver = subscribe_events();

        let error = run_now_on(&conn, "auto-failures-exhausted", now).unwrap_err();
        assert_eq!(error.0, "Re-enable the automation before running it again.");
        assert!(
            events_for_automation(&mut receiver, "auto-failures-exhausted").is_empty(),
            "rejected runNow must not publish events"
        );
        let iteration_count: i64 = conn
            .query_row(
                "SELECT iteration_count FROM automation_definitions \
                 WHERE automation_id = 'auto-failures-exhausted'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(iteration_count, 1);
    }

    #[test]
    fn run_now_claim_rejection_rolls_back_the_run_insert() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-capacity", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 0, iteration_count = 0, updated_at = '2026-06-16T09:00:00.000Z' \
             WHERE automation_id = 'auto-capacity'",
            [],
        )
        .unwrap();
        let error = run_now_on(&conn, "auto-capacity", now).unwrap_err();
        assert_eq!(
            error.0,
            "Automation run capacity or iteration limit was reached."
        );
        let runs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM automation_runs WHERE automation_id = 'auto-capacity'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(runs, 0);
        let (iteration_count, updated_at): (i64, String) = conn
            .query_row(
                "SELECT iteration_count, updated_at FROM automation_definitions WHERE automation_id = 'auto-capacity'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(iteration_count, 0);
        assert_eq!(updated_at, now);
    }

    #[test]
    fn install_salt_is_created_once_and_reused() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let first = get_or_create_install_salt(&conn, now).unwrap();
        let second = get_or_create_install_salt(&conn, "2026-06-16T11:00:00.000Z").unwrap();
        assert_eq!(first, second);
        assert!(first.len() > 20);
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM automation_settings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn switching_automation_account_resets_launch_options_and_clears_heartbeat_target() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "move", "heartbeat", Some("first"));
        let mut patch = json!({
            "id":"move", "modelSelection":{"provider":"codex", "model":"example"},
            "providerOptions":{"codex":{"profile":"one"}}, "acknowledgedRisks":["local-checkout"]
        });
        update_on(&conn, &patch, now).unwrap();
        patch.as_object_mut().unwrap().remove("providerOptions");
        patch["modelSelection"]["instanceId"] = json!("codex");
        patch["modelSelection"]["options"] = json!({"reasoningEffort":"low"});
        let options = || -> Value {
            let raw: String = conn.query_row("SELECT provider_options_json FROM automation_definitions WHERE automation_id='move'", [], |row| row.get(0)).unwrap();
            serde_json::from_str(&raw).unwrap()
        };
        update_on(&conn, &patch, now).unwrap();
        assert_eq!(options()["codex"]["profile"], "one");
        patch["modelSelection"]["instanceId"] = json!("work");
        patch["mode"] = json!("standalone");
        patch["targetThreadId"] = Value::Null;
        let updated = update_on(&conn, &patch, now).unwrap();
        assert!(updated["targetThreadId"].is_null());
        assert_eq!(options(), json!({}));
        assert!(updated.get("providerOptions").is_none());
    }

    #[test]
    fn update_backfills_missing_next_run_at_from_existing_schedule() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-backfill", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"interval\",\"everySeconds\":3600}', \
                 acknowledged_risks_json = '[\"local-checkout\"]', next_run_at = NULL \
             WHERE automation_id = 'auto-backfill'",
            [],
        )
        .unwrap();
        let updated = update_on(
            &conn,
            &json!({"id": "auto-backfill", "name": "Renamed"}),
            now,
        )
        .unwrap();
        assert_eq!(updated["name"], json!("Renamed"));
        assert_eq!(updated["nextRunAt"], json!("2026-06-16T11:00:00.000Z"));
    }

    #[test]
    fn update_backfill_uses_deterministic_jitter_and_clears_manual_schedule() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        conn.execute(
            "INSERT INTO automation_settings (setting_key, setting_value, updated_at) \
             VALUES ('schedule-jitter-salt', 'install-salt', ?1)",
            params![now],
        )
        .unwrap();
        insert_definition(&conn, "automation-a", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET schedule_json = '{\"type\":\"daily\",\"timeOfDay\":\"09:30\"}', \
                 acknowledged_risks_json = '[\"local-checkout\"]', next_run_at = NULL \
             WHERE automation_id = 'automation-a'",
            [],
        )
        .unwrap();
        let updated = update_on(
            &conn,
            &json!({"id": "automation-a", "name": "Daily"}),
            now,
        )
        .unwrap();
        assert_eq!(updated["nextRunAt"], json!("2026-06-17T09:30:15.000Z"));

        let manual = update_on(
            &conn,
            &json!({"id": "automation-a", "schedule": {"type": "manual"}}),
            now,
        )
        .unwrap();
        assert_eq!(manual["schedule"], json!({"type": "manual"}));
        assert_eq!(manual["nextRunAt"], Value::Null);
    }

    #[test]
    fn update_retries_after_concurrent_write_and_merges_latest_state() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-conflict", "standalone", None);
        let attempts = std::cell::Cell::new(0usize);
        let updated = update_on_with_before_save(
            &conn,
            &json!({
                "id": "auto-conflict",
                "name": "Updated after conflict",
                "acknowledgedRisks": ["local-checkout"]
            }),
            now,
            &|conn, attempt| {
                attempts.set(attempt);
                if attempt == 1 {
                    conn.execute(
                        "UPDATE automation_definitions \
                         SET iteration_count = 1, updated_at = '2026-06-16T10:01:00.000Z' \
                         WHERE automation_id = 'auto-conflict'",
                        [],
                    )
                    .map_err(|e| err(e.to_string()))?;
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(attempts.get(), 2);
        assert_eq!(updated["name"], json!("Updated after conflict"));
        assert_eq!(updated["iterationCount"], json!(1));
        assert_eq!(updated["updatedAt"], json!("2026-06-16T10:01:00.001Z"));
    }

    #[test]
    fn update_fails_after_three_concurrent_write_conflicts() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-conflict", "standalone", None);
        let attempts = std::cell::Cell::new(0usize);
        let error = update_on_with_before_save(
            &conn,
            &json!({
                "id": "auto-conflict",
                "name": "Never persisted",
                "acknowledgedRisks": ["local-checkout"]
            }),
            now,
            &|conn, attempt| {
                attempts.set(attempt);
                conn.execute(
                    "UPDATE automation_definitions \
                     SET iteration_count = ?2, updated_at = ?3 WHERE automation_id = ?1",
                    rusqlite::params![
                        "auto-conflict",
                        attempt as i64,
                        format!("2026-06-16T10:00:0{attempt}.000Z"),
                    ],
                )
                .map_err(|e| err(e.to_string()))?;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(attempts.get(), 3);
        assert_eq!(error.0, "The automation changed while saving. Try again.");
        let reloaded = load_definition(&conn, "auto-conflict").unwrap();
        assert_eq!(reloaded["name"], json!("Test automation"));
        assert_eq!(reloaded["iterationCount"], json!(3));
    }

    #[test]
    fn update_rejects_proposal_state_mutation() {
        let conn = test_conn();
        insert_definition(&conn, "auto-proposal", "standalone", None);
        let error = update_on(
            &conn,
            &json!({
                "id": "auto-proposal",
                "name": "Bypass",
                "proposalState": "dismissed"
            }),
            "2026-06-16T10:00:00.000Z",
        )
        .unwrap_err();
        assert_eq!(
            error.0,
            "Automation proposal state can only change through proposal resolution."
        );
    }

    #[test]
    fn update_advances_updated_at_past_previous_value() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-monotonic", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET updated_at = ?1 \
             WHERE automation_id = 'auto-monotonic'",
            params![now],
        )
        .unwrap();
        let updated = update_on(
            &conn,
            &json!({
                "id": "auto-monotonic",
                "name": "Later",
                "acknowledgedRisks": ["local-checkout"]
            }),
            now,
        )
        .unwrap();
        assert_eq!(updated["updatedAt"], json!("2026-06-16T10:00:00.001Z"));
    }

    fn events_for_automation(
        receiver: &mut broadcast::Receiver<Value>,
        automation_id: &str,
    ) -> Vec<Value> {
        drain_matching_events(receiver, |event| match event["type"].as_str() {
            Some("run-upserted") => event["run"]["automationId"] == json!(automation_id),
            Some("definition-upserted") => event["definition"]["id"] == json!(automation_id),
            _ => false,
        })
    }

    fn next_event_matching(
        receiver: &mut broadcast::Receiver<Value>,
        predicate: impl Fn(&Value) -> bool,
    ) -> Value {
        loop {
            match receiver.try_recv() {
                Ok(event) if predicate(&event) => return event,
                Ok(_) => continue,
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Empty) => {
                    panic!("expected matching automation event");
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    panic!("automation event channel closed")
                }
            }
        }
    }

    fn drain_matching_events(
        receiver: &mut broadcast::Receiver<Value>,
        predicate: impl Fn(&Value) -> bool,
    ) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            match receiver.try_recv() {
                Ok(event) => {
                    if predicate(&event) {
                        events.push(event);
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Closed) => break,
            }
        }
        events
    }

    fn set_run_permission_snapshot_provider_options(
        conn: &Connection,
        run_id: &str,
        now: &str,
    ) {
        let snapshot = json!({
            "provider": "codex",
            "modelSelection": {
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-5-codex"
            },
            "runtimeMode": "approval-required",
            "interactionMode": "default",
            "worktreeMode": "local",
            "allowedCapabilities": ["send-turn"],
            "createdAt": now,
            "providerOptions": {"codex": {"apiKey": "do-not-stream"}}
        });
        conn.execute(
            "UPDATE automation_runs SET permission_snapshot_json = ?2 WHERE run_id = ?1",
            params![run_id, snapshot.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn definition_lifecycle_publishes_upstream_stream_events() {
        let conn = test_conn();
        conn.execute(
            "INSERT INTO projection_projects (project_id) VALUES ('project-create')",
            [],
        )
        .unwrap();
        let now = "2026-06-16T10:00:00.000Z";
        let mut receiver = subscribe_events();

        let created = create_on(
            &conn,
            &json!({
                "projectId": "project-create",
                "name": "Lifecycle",
                "prompt": "check status",
                "schedule": {"type": "manual"},
                "modelSelection": {
                    "provider": "codex",
                    "instanceId": "codex",
                    "model": "gpt-5-codex"
                },
                "worktreeMode": "local",
                "acknowledgedRisks": ["local-checkout"],
                "providerOptions": {"codex": {"secret": "do-not-stream"}}
            }),
            now,
        )
        .unwrap();
        let created_id = created["id"].as_str().unwrap().to_string();
        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("definition-upserted")
                && event["definition"]["id"] == json!(created_id)
        });
        assert_eq!(
            event,
            json!({"type": "definition-upserted", "definition": created})
        );
        assert!(event["definition"].get("providerOptions").is_none());

        let updated = update_on(
            &conn,
            &json!({
                "id": created_id,
                "name": "Lifecycle renamed",
                "acknowledgedRisks": ["local-checkout"]
            }),
            now,
        )
        .unwrap();
        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("definition-upserted")
                && event["definition"]["id"] == json!(created_id)
        });
        assert_eq!(
            event,
            json!({"type": "definition-upserted", "definition": updated})
        );

        conn.execute(
            "UPDATE automation_definitions SET proposal_state = 'pending', enabled = 0 \
             WHERE automation_id = ?1",
            params![created_id],
        )
        .unwrap();
        let accepted = resolve_proposal_on(
            &conn,
            &json!({"automationId": created_id, "resolution": "accepted"}),
            now,
        )
        .unwrap();
        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("definition-upserted")
                && event["definition"]["id"] == json!(created_id)
        });
        assert_eq!(
            event,
            json!({"type": "definition-upserted", "definition": accepted["definition"]})
        );

        insert_definition(&conn, "auto-dismiss", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions SET proposal_state = 'pending', enabled = 0 \
             WHERE automation_id = 'auto-dismiss'",
            [],
        )
        .unwrap();
        let dismissed = resolve_proposal_on(
            &conn,
            &json!({"automationId": "auto-dismiss", "resolution": "dismissed"}),
            now,
        )
        .unwrap();
        assert_eq!(dismissed["definition"]["proposalState"], json!("dismissed"));
        assert_eq!(dismissed["definition"]["archivedAt"], json!(now));
        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("definition-deleted")
                && event["automationId"] == json!("auto-dismiss")
        });
        assert_eq!(
            event,
            json!({"type": "definition-deleted", "automationId": "auto-dismiss"})
        );

        let deleted = delete_on(&conn, &created_id, now).unwrap();
        assert_eq!(deleted, json!({}));
        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("definition-deleted")
                && event["automationId"] == json!(created_id)
        });
        assert_eq!(
            event,
            json!({"type": "definition-deleted", "automationId": created_id})
        );
    }

    #[test]
    fn run_stream_sanitizer_strips_permission_provider_options() {
        let run = json!({
            "id": "run-sanitize-options",
            "automationId": "auto-sanitize-options",
            "projectId": "project-1",
            "permissionSnapshot": {
                "provider": "codex",
                "runtimeMode": "approval-required",
                "providerOptions": {"codex": {"apiKey": "secret"}}
            }
        });
        let sanitized = sanitize_run_for_stream(&run);
        assert_eq!(
            sanitized["permissionSnapshot"],
            json!({"provider": "codex", "runtimeMode": "approval-required"})
        );
        assert_eq!(
            run["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("secret")
        );

        let mut receiver = subscribe_events();
        publish_run_upserted(&run);
        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-sanitize-options")
        });
        assert_eq!(event, json!({"type": "run-upserted", "run": sanitized}));
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
    }

    #[test]
    fn run_now_publishes_claimed_run_upserted_after_durable_claim() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-run-publish", "standalone", None);
        let mut receiver = subscribe_events();

        let result = run_now_on(&conn, "auto-run-publish", now).unwrap();
        let run = result["run"].clone();
        let run_id = run["id"].as_str().unwrap().to_string();
        assert_eq!(load_run(&conn, &run_id).unwrap(), run);

        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted") && event["run"]["id"] == json!(run_id)
        });
        assert_eq!(event, json!({"type": "run-upserted", "run": run}));
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        let duplicate = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted") && event["run"]["id"] == json!(run_id)
        });
        assert!(duplicate.is_empty());
    }

    #[test]
    fn run_now_rollback_publishes_no_run_upserted() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-run-reject-publish", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET max_iterations = 0, iteration_count = 0, \
                 updated_at = '2026-06-16T09:00:00.000Z' \
             WHERE automation_id = 'auto-run-reject-publish'",
            [],
        )
        .unwrap();
        let mut receiver = subscribe_events();

        let error = run_now_on(&conn, "auto-run-reject-publish", now).unwrap_err();
        assert_eq!(
            error.0,
            "Automation run capacity or iteration limit was reached."
        );
        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["automationId"] == json!("auto-run-reject-publish")
        });
        assert!(events.is_empty());
    }

    #[test]
    fn cancel_run_publishes_run_upserted_after_durable_write() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-cancel-publish", "standalone", None);
        insert_active_run(
            &conn,
            "run-cancel-publish",
            "auto-cancel-publish",
            None,
            "running",
            "manual",
            now,
        );
        set_run_permission_snapshot_provider_options(&conn, "run-cancel-publish", now);
        let mut receiver = subscribe_events();

        let run = cancel_run_on(&conn, "run-cancel-publish", now).unwrap();
        assert_eq!(run["status"], json!("cancelled"));
        assert_eq!(run["finishedAt"], json!(now));
        assert_eq!(run["result"], cancelled_run_result());
        assert_eq!(
            run["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
        assert_eq!(load_run(&conn, "run-cancel-publish").unwrap(), run);

        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-publish")
        });
        assert_eq!(
            event,
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&run)})
        );
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert_eq!(
            event["run"]["permissionSnapshot"]["provider"],
            json!("codex")
        );
        let duplicate = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-publish")
        });
        assert!(duplicate.is_empty());
    }

    #[test]
    fn cancel_run_write_failure_publishes_no_run_upserted() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_active_run(
            &conn,
            "run-cancel-readonly",
            "auto-cancel-readonly",
            None,
            "running",
            "manual",
            now,
        );
        conn.execute_batch("PRAGMA query_only = ON").unwrap();
        let mut receiver = subscribe_events();

        let error = cancel_run_on(&conn, "run-cancel-readonly", now).unwrap_err();
        assert_eq!(error.0, "Failed to cancel automation run.");
        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-readonly")
        });
        assert!(events.is_empty());
    }

    #[test]
    fn cancel_run_cancels_claimed_and_deferred_pending_runs_without_iteration_refund() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-cancel-deferred", "heartbeat", None);
        conn.execute(
            "UPDATE automation_definitions SET iteration_count = 2 \
             WHERE automation_id = 'auto-cancel-deferred'",
            [],
        )
        .unwrap();
        insert_active_run(
            &conn,
            "run-cancel-deferred",
            "auto-cancel-deferred",
            None,
            "pending",
            "manual",
            now,
        );
        conn.execute(
            "UPDATE automation_runs \
             SET deferred_until = '2026-06-16T10:00:15.000Z', \
                 claimed_by = 'deferred-worker', \
                 claimed_at = '2026-06-16T09:59:00.000Z', \
                 lease_expires_at = '2026-06-16T10:05:00.000Z' \
             WHERE run_id = 'run-cancel-deferred'",
            [],
        )
        .unwrap();
        set_run_permission_snapshot_provider_options(&conn, "run-cancel-deferred", now);
        insert_active_run(
            &conn,
            "run-cancel-claimed",
            "auto-cancel-deferred",
            None,
            "claimed",
            "manual",
            now,
        );
        conn.execute(
            "UPDATE automation_runs \
             SET claimed_by = 'claim-worker', \
                 claimed_at = '2026-06-16T09:58:00.000Z', \
                 lease_expires_at = '2026-06-16T10:05:00.000Z' \
             WHERE run_id = 'run-cancel-claimed'",
            [],
        )
        .unwrap();
        insert_active_run(
            &conn,
            "run-cancel-waiting",
            "auto-cancel-deferred",
            None,
            "waiting-for-approval",
            "manual",
            now,
        );
        let mut receiver = subscribe_events();

        let deferred = cancel_run_on(&conn, "run-cancel-deferred", now).unwrap();
        assert_eq!(deferred["status"], json!("cancelled"));
        assert_eq!(deferred["finishedAt"], json!(now));
        assert_eq!(deferred["deferredUntil"], Value::Null);
        assert_eq!(deferred["claimedBy"], Value::Null);
        assert_eq!(deferred["leaseExpiresAt"], Value::Null);
        assert_eq!(deferred["claimedAt"], json!("2026-06-16T09:59:00.000Z"));
        assert_eq!(deferred["result"], cancelled_run_result());
        assert_eq!(
            deferred["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
        assert_eq!(load_run(&conn, "run-cancel-deferred").unwrap(), deferred);

        let claimed = cancel_run_on(&conn, "run-cancel-claimed", now).unwrap();
        assert_eq!(claimed["status"], json!("cancelled"));
        assert_eq!(claimed["finishedAt"], json!(now));
        assert_eq!(claimed["claimedBy"], Value::Null);
        assert_eq!(claimed["leaseExpiresAt"], Value::Null);
        assert_eq!(claimed["claimedAt"], json!("2026-06-16T09:58:00.000Z"));
        assert_eq!(claimed["result"], cancelled_run_result());
        assert_eq!(load_run(&conn, "run-cancel-claimed").unwrap(), claimed);

        let waiting = cancel_run_on(&conn, "run-cancel-waiting", now).unwrap();
        assert_eq!(waiting["status"], json!("cancelled"));
        assert_eq!(waiting["finishedAt"], json!(now));
        assert_eq!(waiting["result"], cancelled_run_result());
        assert_eq!(load_run(&conn, "run-cancel-waiting").unwrap(), waiting);

        let iteration_count: i64 = conn
            .query_row(
                "SELECT iteration_count FROM automation_definitions \
                 WHERE automation_id = 'auto-cancel-deferred'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(iteration_count, 2);

        let deferred_event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-deferred")
        });
        assert_eq!(
            deferred_event,
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&deferred)})
        );
        assert!(
            deferred_event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        let claimed_event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-claimed")
        });
        assert_eq!(
            claimed_event,
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&claimed)})
        );
        let waiting_event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-waiting")
        });
        assert_eq!(
            waiting_event,
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&waiting)})
        );
    }

    #[test]
    fn cancel_run_terminal_statuses_are_unchanged_noops_with_sanitized_publication() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let previous = "2026-06-16T09:30:00.000Z";
        insert_definition(&conn, "auto-cancel-terminal", "standalone", None);
        let mut receiver = subscribe_events();

        for status in ["succeeded", "failed", "interrupted", "skipped"] {
            let run_id = format!("run-cancel-terminal-{status}");
            insert_active_run(
                &conn,
                &run_id,
                "auto-cancel-terminal",
                None,
                status,
                "manual",
                previous,
            );
            let original_result = json!({
                "outcome": "findings",
                "summary": format!("original {status} result"),
                "severity": "info",
                "unread": false,
                "archivedAt": null,
            });
            conn.execute(
                "UPDATE automation_runs \
                 SET finished_at = ?2, result_json = ?3, updated_at = ?2 \
                 WHERE run_id = ?1",
                params![run_id, previous, original_result.to_string()],
            )
            .unwrap();
            set_run_permission_snapshot_provider_options(&conn, &run_id, previous);
            let before = load_run(&conn, &run_id).unwrap();

            let returned = cancel_run_on(&conn, &run_id, now).unwrap();
            assert_eq!(returned, before);
            assert_eq!(returned["status"], json!(status));
            assert_eq!(returned["finishedAt"], json!(previous));
            assert_eq!(returned["updatedAt"], json!(previous));
            assert_eq!(returned["result"], original_result);
            assert_eq!(load_run(&conn, &run_id).unwrap(), before);

            let event = next_event_matching(&mut receiver, |event| {
                event["type"] == json!("run-upserted")
                    && event["run"]["id"] == json!(run_id)
            });
            assert_eq!(
                event,
                json!({"type": "run-upserted", "run": sanitize_run_for_stream(&before)})
            );
            assert!(
                event["run"]["permissionSnapshot"]
                    .get("providerOptions")
                    .is_none()
            );
        }
    }

    #[test]
    fn cancel_run_already_cancelled_keeps_canonical_result_shape() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let previous_finished = "2026-06-16T09:30:00.000Z";
        let previous_updated = "2026-06-16T09:31:00.000Z";
        insert_active_run(
            &conn,
            "run-cancel-twice",
            "auto-cancel-twice",
            None,
            "cancelled",
            "manual",
            previous_finished,
        );
        conn.execute(
            "UPDATE automation_runs \
             SET finished_at = ?2, updated_at = ?3, \
                 result_json = '{\"outcome\":\"unknown\",\"summary\":\"stale\",\"unread\":false,\"archivedAt\":null}' \
             WHERE run_id = ?1",
            params!["run-cancel-twice", previous_finished, previous_updated],
        )
        .unwrap();
        set_run_permission_snapshot_provider_options(&conn, "run-cancel-twice", previous_finished);
        let mut receiver = subscribe_events();

        let returned = cancel_run_on(&conn, "run-cancel-twice", now).unwrap();
        assert_eq!(returned["status"], json!("cancelled"));
        assert_eq!(returned["finishedAt"], json!(previous_finished));
        assert_eq!(returned["updatedAt"], json!(now));
        assert_eq!(returned["result"], cancelled_run_result());
        assert_eq!(load_run(&conn, "run-cancel-twice").unwrap(), returned);

        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-twice")
        });
        assert_eq!(
            event,
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&returned)})
        );
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
    }

    #[test]
    fn cancel_run_missing_row_rejection_publishes_no_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let mut receiver = subscribe_events();

        let error = cancel_run_on(&conn, "run-cancel-missing", now).unwrap_err();
        assert_eq!(error.0, "Failed to cancel automation run.");
        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-missing")
        });
        assert!(events.is_empty());
    }

    #[test]
    fn cancel_run_result_write_failure_publishes_no_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_active_run(
            &conn,
            "run-cancel-result-fail",
            "auto-cancel-result-fail",
            None,
            "running",
            "manual",
            now,
        );
        conn.execute_batch(
            "CREATE TRIGGER fail_cancel_result_update \
             BEFORE UPDATE OF result_json ON automation_runs \
             BEGIN SELECT RAISE(ABORT, 'result write failed'); END;",
        )
        .unwrap();
        let mut receiver = subscribe_events();

        let error = cancel_run_on(&conn, "run-cancel-result-fail", now).unwrap_err();
        assert_eq!(error.0, "Failed to update automation run result.");
        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-cancel-result-fail")
        });
        assert!(events.is_empty());
        let stored = load_run(&conn, "run-cancel-result-fail").unwrap();
        assert_eq!(stored["status"], json!("cancelled"));
        assert_eq!(stored["finishedAt"], json!(now));
        assert_eq!(stored["result"], Value::Null);
    }

    #[test]
    fn delete_cancels_active_runs_in_creation_order_before_definition_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-delete-order", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET provider_options_json = '{\"codex\":{\"apiKey\":\"definition-secret\"}}' \
             WHERE automation_id = 'auto-delete-order'",
            [],
        )
        .unwrap();
        insert_active_run(
            &conn,
            "run-delete-second",
            "auto-delete-order",
            None,
            "running",
            "manual",
            now,
        );
        conn.execute(
            "UPDATE automation_runs SET created_at = '2026-06-16T09:00:02.000Z' \
             WHERE run_id = 'run-delete-second'",
            [],
        )
        .unwrap();
        set_run_permission_snapshot_provider_options(&conn, "run-delete-second", now);
        insert_active_run(
            &conn,
            "run-delete-first",
            "auto-delete-order",
            None,
            "pending",
            "manual",
            now,
        );
        conn.execute(
            "UPDATE automation_runs \
             SET created_at = '2026-06-16T09:00:01.000Z', \
                 deferred_until = '2026-06-16T09:30:00.000Z' \
             WHERE run_id = 'run-delete-first'",
            [],
        )
        .unwrap();
        set_run_permission_snapshot_provider_options(&conn, "run-delete-first", now);
        insert_active_run(
            &conn,
            "run-delete-done",
            "auto-delete-order",
            None,
            "succeeded",
            "manual",
            "2026-06-16T08:00:00.000Z",
        );
        let mut receiver = subscribe_events();

        delete_on(&conn, "auto-delete-order", now).unwrap();

        let first = load_run(&conn, "run-delete-first").unwrap();
        let second = load_run(&conn, "run-delete-second").unwrap();
        assert_eq!(first["status"], json!("cancelled"));
        assert_eq!(first["deferredUntil"], Value::Null);
        assert_eq!(first["result"], cancelled_run_result());
        assert_eq!(second["status"], json!("cancelled"));
        assert_eq!(second["result"], cancelled_run_result());
        assert_eq!(
            second["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
        let done = load_run(&conn, "run-delete-done").unwrap();
        assert_eq!(done["status"], json!("succeeded"));
        assert_eq!(done["result"], Value::Null);

        let events = drain_matching_events(&mut receiver, |event| {
            (event["type"] == json!("run-upserted")
                && event["run"]["automationId"] == json!("auto-delete-order"))
                || (event["type"] == json!("definition-deleted")
                    && event["automationId"] == json!("auto-delete-order"))
        });
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[0],
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&first)})
        );
        assert_eq!(
            events[1],
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&second)})
        );
        assert_eq!(
            events[2],
            json!({"type": "definition-deleted", "automationId": "auto-delete-order"})
        );
        for event in &events[..2] {
            assert!(
                event["run"]["permissionSnapshot"]
                    .get("providerOptions")
                    .is_none()
            );
        }
        let stored_provider_options: String = conn
            .query_row(
                "SELECT provider_options_json FROM automation_definitions \
                 WHERE automation_id = 'auto-delete-order'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stored_provider_options.contains("definition-secret"));
    }

    #[test]
    fn interrupt_command_for_run_matches_upstream_shape() {
        let now = "2026-06-16T10:00:00.000Z";
        let with_turn = json!({
            "id": "run-interrupt-command",
            "threadId": "thread-interrupt-command",
            "turnId": "turn-interrupt-command",
        });
        assert_eq!(
            interrupt_command_for_run(&with_turn, now),
            Some(json!({
                "type": "thread.turn.interrupt",
                "commandId": "automation:run-interrupt-command:interrupt",
                "threadId": "thread-interrupt-command",
                "turnId": "turn-interrupt-command",
                "createdAt": now,
            }))
        );
        let without_turn = json!({
            "id": "run-interrupt-command-2",
            "threadId": "thread-interrupt-command-2",
            "turnId": null,
        });
        assert_eq!(
            interrupt_command_for_run(&without_turn, now),
            Some(json!({
                "type": "thread.turn.interrupt",
                "commandId": "automation:run-interrupt-command-2:interrupt",
                "threadId": "thread-interrupt-command-2",
                "createdAt": now,
            }))
        );
        assert_eq!(
            interrupt_command_for_run(
                &json!({"id": "run-interrupt-command-3", "threadId": null}),
                now
            ),
            None
        );
    }

    #[test]
    fn cancel_and_delete_dispatch_thread_turn_interrupt_best_effort() {
        let state = CancelStateDir::new("interrupt-handoff");
        let conn = state.conn();
        let now = "2026-06-16T10:00:00.000Z";
        conn.execute(
            "INSERT INTO automation_definitions \
             (automation_id, project_id, name, prompt, schedule_json, enabled, \
              model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
              stop_on_error, minimum_interval_seconds, retry_policy_json, misfire_policy, \
              acknowledged_risks_json, iteration_count, created_at, updated_at) \
             VALUES ('auto-interrupt', 'project-1', 'Interrupt', 'check status', \
                     '{\"type\":\"manual\"}', 1, \
                     '{\"provider\":\"codex\",\"model\":\"gpt-5-codex\"}', \
                     'approval-required', 'default', 'local', 'standalone', 1, 60, \
                     '{\"type\":\"none\"}', 'coalesce', '[]', 0, ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, \
              scheduled_for, claimed_by, claimed_at, lease_expires_at, started_at, \
              permission_snapshot_json, created_at, updated_at) \
             VALUES ('run-interrupt', 'auto-interrupt', 'project-1', 'thread-interrupt', \
                     'turn-interrupt', 'manual', 'running', ?1, 'worker', ?1, ?2, ?1, \
                     '{}', ?1, ?1)",
            params![now, "2026-06-16T10:05:00.000Z"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, created_at, updated_at, runtime_mode, \
              interaction_mode, model_selection_json, env_mode) \
             VALUES ('thread-interrupt', 'project-1', 'Interrupt thread', ?1, ?1, \
                     'approval-required', 'default', \
                     '{\"provider\":\"codex\",\"model\":\"gpt-5-codex\"}', 'local')",
            params![now],
        )
        .unwrap();

        let cancelled = cancel_run_on(&conn, "run-interrupt", now).unwrap();
        assert_eq!(cancelled["status"], json!("cancelled"));
        assert_eq!(cancelled["result"], cancelled_run_result());

        let (stream_id, command_id, payload_json): (String, Option<String>, String) = conn
            .query_row(
                "SELECT stream_id, command_id, payload_json FROM orchestration_events \
                 WHERE event_type = 'thread.turn-interrupt-requested' \
                   AND stream_id = 'thread-interrupt'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stream_id, "thread-interrupt");
        assert_eq!(
            command_id.as_deref(),
            Some("automation:run-interrupt:interrupt")
        );
        let payload: Value = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(payload["threadId"], json!("thread-interrupt"));
        assert_eq!(payload["turnId"], json!("turn-interrupt"));
        assert_eq!(payload["createdAt"], json!(now));

        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, \
              scheduled_for, permission_snapshot_json, created_at, updated_at) \
             VALUES ('run-interrupt-missing-thread', 'auto-interrupt', 'project-1', \
                     'missing-interrupt-thread', NULL, 'manual', 'running', ?1, '{}', ?1, ?1)",
            params![now],
        )
        .unwrap();
        let missing_thread = cancel_run_on(&conn, "run-interrupt-missing-thread", now).unwrap();
        assert_eq!(missing_thread["status"], json!("cancelled"));
        let interrupt_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events \
                 WHERE event_type = 'thread.turn-interrupt-requested'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(interrupt_events, 1);

        conn.execute(
            "INSERT INTO automation_definitions \
             (automation_id, project_id, name, prompt, schedule_json, enabled, \
              model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
              stop_on_error, minimum_interval_seconds, retry_policy_json, misfire_policy, \
              acknowledged_risks_json, iteration_count, created_at, updated_at) \
             VALUES ('auto-delete-interrupt', 'project-1', 'Delete interrupt', 'check', \
                     '{\"type\":\"manual\"}', 1, \
                     '{\"provider\":\"codex\",\"model\":\"gpt-5-codex\"}', \
                     'approval-required', 'default', 'local', 'standalone', 1, 60, \
                     '{\"type\":\"none\"}', 'coalesce', '[]', 0, ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, \
              scheduled_for, permission_snapshot_json, created_at, updated_at) \
             VALUES ('run-delete-interrupt', 'auto-delete-interrupt', 'project-1', \
                     'thread-delete-interrupt', NULL, 'manual', 'running', ?1, '{}', ?1, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, created_at, updated_at, runtime_mode, \
              interaction_mode, model_selection_json, env_mode) \
             VALUES ('thread-delete-interrupt', 'project-1', 'Delete interrupt thread', \
                     ?1, ?1, 'approval-required', 'default', \
                     '{\"provider\":\"codex\",\"model\":\"gpt-5-codex\"}', 'local')",
            params![now],
        )
        .unwrap();
        delete_on(&conn, "auto-delete-interrupt", now).unwrap();
        let delete_interrupts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events \
                 WHERE event_type = 'thread.turn-interrupt-requested' \
                   AND stream_id = 'thread-delete-interrupt'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delete_interrupts, 1);
    }

    #[test]
    fn mark_run_read_publishes_sanitized_run_upserted_after_write() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_active_run(
            &conn,
            "run-mark-read",
            "auto-mark-read",
            None,
            "succeeded",
            "manual",
            now,
        );
        set_run_permission_snapshot_provider_options(&conn, "run-mark-read", now);
        let mut receiver = subscribe_events();

        let run = mark_run_read_on(&conn, "run-mark-read", false, now).unwrap();
        assert_eq!(run["result"]["unread"], json!(false));
        assert_eq!(run["result"]["archivedAt"], Value::Null);
        assert_eq!(
            run["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
        assert_eq!(load_run(&conn, "run-mark-read").unwrap(), run);

        let event = next_event_matching(&mut receiver, |event| {
            event["type"] == json!("run-upserted") && event["run"]["id"] == json!("run-mark-read")
        });
        assert_eq!(
            event,
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&run)})
        );
        assert!(
            event["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        let duplicate = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted") && event["run"]["id"] == json!("run-mark-read")
        });
        assert!(duplicate.is_empty());
    }

    #[test]
    fn archive_run_publishes_sanitized_run_upserted_for_archive_and_restore() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_active_run(
            &conn,
            "run-archive",
            "auto-archive",
            None,
            "succeeded",
            "manual",
            now,
        );
        set_run_permission_snapshot_provider_options(&conn, "run-archive", now);
        let mut receiver = subscribe_events();

        let archived = archive_run_on(&conn, "run-archive", true, now).unwrap();
        assert_eq!(archived["result"]["unread"], json!(false));
        assert_eq!(archived["result"]["archivedAt"], json!(now));
        assert_eq!(
            archived["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
        assert_eq!(load_run(&conn, "run-archive").unwrap(), archived);

        let restored = archive_run_on(&conn, "run-archive", false, now).unwrap();
        assert_eq!(restored["result"]["unread"], json!(false));
        assert_eq!(restored["result"]["archivedAt"], Value::Null);
        assert_eq!(load_run(&conn, "run-archive").unwrap(), restored);

        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted") && event["run"]["id"] == json!("run-archive")
        });
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&archived)})
        );
        assert_eq!(
            events[1],
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&restored)})
        );
        for event in &events {
            assert!(
                event["run"]["permissionSnapshot"]
                    .get("providerOptions")
                    .is_none()
            );
        }
    }

    #[test]
    fn run_actions_on_missing_rows_publish_no_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        let mut receiver = subscribe_events();

        let read_error = mark_run_read_on(&conn, "run-missing", false, now).unwrap_err();
        assert_eq!(read_error.0, "Failed to update automation run.");
        let archive_error = archive_run_on(&conn, "run-missing", true, now).unwrap_err();
        assert_eq!(archive_error.0, "Failed to update automation run.");

        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted") && event["run"]["id"] == json!("run-missing")
        });
        assert!(events.is_empty());
    }

    #[test]
    fn run_actions_with_failed_write_publish_no_event() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_active_run(
            &conn,
            "run-action-readonly",
            "auto-action-readonly",
            None,
            "succeeded",
            "manual",
            now,
        );
        let mut receiver = subscribe_events();
        conn.execute_batch("PRAGMA query_only = ON").unwrap();

        assert!(mark_run_read_on(&conn, "run-action-readonly", false, now).is_err());
        assert!(archive_run_on(&conn, "run-action-readonly", true, now).is_err());
        let events = drain_matching_events(&mut receiver, |event| {
            event["type"] == json!("run-upserted")
                && event["run"]["id"] == json!("run-action-readonly")
        });
        assert!(events.is_empty());
        assert_eq!(
            load_run(&conn, "run-action-readonly").unwrap()["result"],
            Value::Null
        );
    }

    #[test]
    fn list_result_sanitizes_provider_options_for_definitions_and_runs() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-list", "standalone", None);
        conn.execute(
            "UPDATE automation_definitions \
             SET provider_options_json = '{\"codex\":{\"apiKey\":\"definition-secret\"}}' \
             WHERE automation_id = 'auto-list'",
            [],
        )
        .unwrap();
        insert_active_run(
            &conn,
            "run-list",
            "auto-list",
            None,
            "succeeded",
            "manual",
            now,
        );
        set_run_permission_snapshot_provider_options(&conn, "run-list", now);

        let listed = list_result_on(&conn, &json!({})).unwrap();
        assert_eq!(listed["definitions"][0]["id"], json!("auto-list"));
        assert!(listed["definitions"][0].get("providerOptions").is_none());
        assert_eq!(listed["runs"][0]["id"], json!("run-list"));
        assert_eq!(
            listed["runs"][0]["permissionSnapshot"]["provider"],
            json!("codex")
        );
        assert!(
            listed["runs"][0]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );

        let stored = load_run(&conn, "run-list").unwrap();
        assert_eq!(
            stored["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
    }

    #[test]
    fn delete_publishes_active_run_cancellations_before_definition_deleted() {
        let conn = test_conn();
        let now = "2026-06-16T10:00:00.000Z";
        insert_definition(&conn, "auto-delete-publish", "standalone", None);
        insert_active_run(
            &conn,
            "run-delete-active",
            "auto-delete-publish",
            None,
            "running",
            "manual",
            now,
        );
        set_run_permission_snapshot_provider_options(&conn, "run-delete-active", now);
        insert_active_run(
            &conn,
            "run-delete-done",
            "auto-delete-publish",
            None,
            "succeeded",
            "manual",
            now,
        );
        let mut receiver = subscribe_events();

        let deleted = delete_on(&conn, "auto-delete-publish", now).unwrap();
        assert_eq!(deleted, json!({}));
        assert_eq!(
            load_definition(&conn, "auto-delete-publish").unwrap()["archivedAt"],
            json!(now)
        );
        let stored = load_run(&conn, "run-delete-active").unwrap();
        assert_eq!(stored["status"], json!("cancelled"));
        assert_eq!(stored["result"], cancelled_run_result());
        assert_eq!(
            stored["permissionSnapshot"]["providerOptions"]["codex"]["apiKey"],
            json!("do-not-stream")
        );
        let untouched = load_run(&conn, "run-delete-done").unwrap();
        assert_eq!(untouched["status"], json!("succeeded"));
        assert_eq!(untouched["result"], Value::Null);

        let events = drain_matching_events(&mut receiver, |event| {
            (event["type"] == json!("run-upserted")
                && (event["run"]["id"] == json!("run-delete-active")
                    || event["run"]["id"] == json!("run-delete-done")))
                || (event["type"] == json!("definition-deleted")
                    && event["automationId"] == json!("auto-delete-publish"))
        });
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], json!("run-upserted"));
        assert_eq!(events[0]["run"]["id"], json!("run-delete-active"));
        assert_eq!(
            events[0],
            json!({"type": "run-upserted", "run": sanitize_run_for_stream(&stored)})
        );
        assert!(
            events[0]["run"]["permissionSnapshot"]
                .get("providerOptions")
                .is_none()
        );
        assert_eq!(
            events[1],
            json!({"type": "definition-deleted", "automationId": "auto-delete-publish"})
        );
    }
}
