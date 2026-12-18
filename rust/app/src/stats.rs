//! `stats.*` — profile stats, token stats, recap and usage analytics, computed
//! natively from a byte copy of `state.sqlite` (the upstream process holds an
//! exclusive lock). Aggregation logic lives in the ported `*-rs` crates; this
//! module owns the SQL and the row shaping.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::todo::WsErr;

mod pricing;
mod sessions;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("STATS"))
}

// ── DB access ─────────────────────────────────────────────────────────────

/// Byte-copy `state.sqlite` (+ WAL, named `<copy>-wal`) into temp so reads work
/// while upstream holds the lock. The guard deletes the copies on drop.
struct StateCopy {
    conn: Connection,
    db: PathBuf,
    wal: PathBuf,
}

impl Drop for StateCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.db);
        let _ = std::fs::remove_file(&self.wal);
    }
}

fn open_state_copy() -> Option<StateCopy> {
    let db = PathBuf::from(crate::todo::state_dir()).join("state.sqlite");
    let tmp = std::env::temp_dir().join(format!(
        "synara-stats-{}.sqlite",
        crate::orchestration_engine::uuid_v4()
    ));
    let tmp_wal = PathBuf::from(format!("{}-wal", tmp.display()));
    std::fs::copy(&db, &tmp).ok()?;
    let wal = db.with_file_name("state.sqlite-wal");
    if wal.exists() {
        let _ = std::fs::copy(&wal, &tmp_wal);
    }
    let conn = Connection::open(&tmp).ok()?;
    Some(StateCopy {
        conn,
        db: tmp,
        wal: tmp_wal,
    })
}

/// Run a query with no params, mapping each row to a JSON object keyed by
/// column name. Missing tables/columns yield an empty result, not an error —
/// stats are best-effort over whatever schema the DB has.
fn query_rows(conn: &Connection, sql: &str) -> Vec<Value> {
    query_rows_params(conn, sql, &[])
}

fn query_rows_params(conn: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Vec<Value> {
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let names: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let Ok(mut rows) = stmt.query(params) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let mut obj = serde_json::Map::new();
        for (i, name) in names.iter().enumerate() {
            let v: Value = match row.get_ref(i) {
                Ok(rusqlite::types::ValueRef::Null) => Value::Null,
                Ok(rusqlite::types::ValueRef::Integer(n)) => json!(n),
                Ok(rusqlite::types::ValueRef::Real(f)) => json!(f),
                Ok(rusqlite::types::ValueRef::Text(t)) => {
                    Value::String(String::from_utf8_lossy(t).into_owned())
                }
                Ok(rusqlite::types::ValueRef::Blob(_)) | Err(_) => Value::Null,
            };
            obj.insert(name.clone(), v);
        }
        out.push(Value::Object(obj));
    }
    out
}

fn query_count(conn: &Connection, sql: &str) -> f64 {
    conn.prepare(sql)
        .and_then(|mut s| s.query_row([], |r| r.get::<_, f64>(0)))
        .unwrap_or(0.0)
}

// ── JS-side helpers ─────────────────────────────────────────────────────────

fn member<'a>(v: &'a Value, k: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    v.get(k).unwrap_or(&NULL)
}

fn s(v: &Value) -> Option<&str> {
    v.as_str()
}

fn n(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// Epoch ms from an ISO-8601 string (`YYYY-MM-DD[THH:MM[:SS[.fff]]][Z|±HH:MM]`),
/// covering the `created_at` / payload formats the projections write.
fn date_parse_ms(v: &Value) -> f64 {
    let Some(t) = v.as_str() else {
        return n(v);
    };
    let b = t.as_bytes();
    if b.len() < 10 {
        return t.trim().parse::<f64>().unwrap_or(f64::NAN);
    }
    let digit = |i: usize| -> Option<i64> {
        let d = b.get(i)?;
        d.is_ascii_digit().then(|| (d - b'0') as i64)
    };
    let take = |i: usize, len: usize| -> Option<i64> {
        (0..len).try_fold(0i64, |acc, k| Some(acc * 10 + digit(i + k)?))
    };
    let (Some(y), Some(mo), Some(d)) = (take(0, 4), take(5, 2), take(8, 2)) else {
        return f64::NAN;
    };
    let mut h = 0;
    let mut mi = 0;
    let mut se = 0;
    let mut frac = 0.0;
    let mut tz_ms = 0i64;
    if b.len() > 10 && b[10] == b'T' {
        h = take(11, 2).unwrap_or(0);
        mi = take(14, 2).unwrap_or(0);
        if b.get(16) == Some(&b':') {
            se = take(17, 2).unwrap_or(0);
            if b.get(19) == Some(&b'.') {
                let mut i = 20;
                let mut div = 1000.0;
                while let Some(dg) = digit(i) {
                    frac += dg as f64 * div;
                    div /= 10.0;
                    i += 1;
                }
            }
        }
        // Trailing Z or ±HH:MM offset.
        if let Some(&sign) = b.get(b.len() - 6).filter(|c| **c == b'+' || **c == b'-') {
            let hh = take(b.len() - 5, 2).unwrap_or(0);
            let mm = take(b.len() - 2, 2).unwrap_or(0);
            tz_ms = (hh * 3_600_000 + mm * 60_000) * if sign == b'-' { -1 } else { 1 };
        }
    }
    // Days from civil (Howard Hinnant).
    let y_adj = y - if mo <= 2 { 1 } else { 0 };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mo2 = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mo2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    (days * 86_400_000 + h * 3_600_000 + mi * 60_000 + se * 1000) as f64 + frac - tz_ms as f64
}

/// `(YYYY-MM-DD, weekday 0=Sun..6=Sat)` for `ms` shifted by `offset_minutes`.
fn local_day(ms: f64, offset_minutes: f64) -> (String, i64) {
    let shifted = ms + offset_minutes * 60_000.0;
    let days = (shifted / 86_400_000.0).floor() as i64;
    // Civil from days (Hinnant).
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    let weekday = (days + 4).rem_euclid(7); // 1970-01-01 was a Thursday.
    (format!("{y:04}-{mo:02}-{d:02}"), weekday)
}

/// `YYYY-MM-DDTHH:MM` of the UTC quarter hour containing `ms`.
fn hour_bucket(ms: f64) -> String {
    let q = (ms / 900_000.0).floor() * 900_000.0;
    let (day, _) = local_day(q, 0.0);
    let mins = ((q / 60_000.0) as i64).rem_euclid(1440);
    format!("{day}T{:02}:{:02}", mins / 60, mins % 60)
}

const HEATMAP_WINDOW_DAYS: i64 = 274;
const SKILL_RESULT_LIMIT: usize = 12;

fn non_empty_string(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    let trimmed = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn num_or_zero(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().filter(|v| v.is_finite()).unwrap_or(0.0),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(0.0),
        Value::Bool(flag) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Value::Null => 0.0,
        _ => 0.0,
    }
}

fn normalized_provider_kind(provider: Option<&str>, model: Option<&str>) -> String {
    let provider_value = provider
        .map(|value| Value::String(value.to_string()))
        .unwrap_or(Value::Null);
    let model_value = model.map(|value| Value::String(value.to_string()));
    profilestats_rs::port::normalize_provider_kind(provider_value, model_value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into())
}

fn format_hour(hour: i64) -> String {
    let normalized = ((hour % 24) + 24) % 24;
    if normalized == 0 {
        "12 AM".to_string()
    } else if normalized == 12 {
        "12 PM".to_string()
    } else if normalized < 12 {
        format!("{normalized} AM")
    } else {
        format!("{} PM", normalized - 12)
    }
}

fn arc_name(start_hour: i64) -> &'static str {
    if start_hour < 5 {
        "Late-Night Dev Arc"
    } else if start_hour < 9 {
        "Early Bird Arc"
    } else if start_hour < 12 {
        "Morning Arc"
    } else if start_hour < 17 {
        "Afternoon Arc"
    } else if start_hour < 21 {
        "Evening Arc"
    } else {
        "Night Owl Arc"
    }
}

fn compute_streaks(active_days_asc: &[String], today_key: &str) -> (i64, i64) {
    if active_days_asc.is_empty() {
        return (0, 0);
    }
    let set: HashSet<&str> = active_days_asc.iter().map(String::as_str).collect();
    let mut longest = 0i64;
    let mut run = 0i64;
    let mut previous: Option<&str> = None;
    for day in active_days_asc {
        run = if previous.is_some_and(|prev| add_days_iso(prev, 1) == day.as_str()) {
            run + 1
        } else {
            1
        };
        longest = longest.max(run);
        previous = Some(day.as_str());
    }
    let yesterday = add_days_iso(today_key, -1);
    let mut anchor = if set.contains(today_key) {
        Some(today_key.to_string())
    } else if set.contains(yesterday.as_str()) {
        Some(yesterday)
    } else {
        None
    };
    let mut current = 0i64;
    while let Some(day) = anchor {
        if !set.contains(day.as_str()) {
            break;
        }
        current += 1;
        anchor = Some(add_days_iso(&day, -1));
    }
    (current, longest)
}

fn add_days_iso(day: &str, delta: i64) -> String {
    let ms = date_parse_ms(&Value::String(format!("{day}T00:00:00Z"))) + delta as f64 * 86_400_000.0;
    local_day(ms, 0.0).0
}

fn weekday_of(day: &str) -> i64 {
    let ms = date_parse_ms(&Value::String(format!("{day}T00:00:00Z")));
    local_day(ms, 0.0).1
}

fn percent1(part: f64, total: f64) -> f64 {
    if total > 0.0 {
        ((part / total) * 1000.0).round() / 10.0
    } else {
        0.0
    }
}

/// Approximation of JS `localeCompare` for the short ASCII provider, instance
/// and model identifiers sorted by the profile token models list.
fn compare_text(left: &str, right: &str) -> Ordering {
    let mut left_chars = left.chars();
    let mut right_chars = right.chars();
    loop {
        match (left_chars.next(), right_chars.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(l), Some(r)) => {
                let l_lower: String = l.to_lowercase().collect();
                let r_lower: String = r.to_lowercase().collect();
                let ord = l_lower.cmp(&r_lower);
                if ord != Ordering::Equal {
                    return ord;
                }
                if l != r {
                    if l.is_uppercase() != r.is_uppercase() {
                        return if l.is_uppercase() {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        };
                    }
                    return l.cmp(&r);
                }
            }
        }
    }
}

fn normalize_provider_instance_id(value: Option<&str>) -> String {
    let Some(raw) = value else {
        return "unknown".to_string();
    };
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return "unknown".to_string();
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return "unknown".to_string();
    };
    if !first.is_ascii_alphabetic()
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return "unknown".to_string();
    }
    trimmed.to_string()
}

fn normalized_model(value: Option<String>) -> String {
    let Some(raw) = value else {
        return "unknown".to_string();
    };
    let trimmed = raw.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn build_heatmap(count_by_day: &HashMap<String, (f64, i64)>, today_key: &str) -> Vec<Value> {
    let window_start = add_days_iso(today_key, -(HEATMAP_WINDOW_DAYS - 1));
    let mut active_counts: Vec<f64> = count_by_day
        .iter()
        .filter(|(day, (count, _))| {
            day.as_str() >= window_start.as_str()
                && day.as_str() <= today_key
                && *count > 0.0
        })
        .map(|(_, (count, _))| *count)
        .collect();
    active_counts.sort_by(|a, b| a.total_cmp(b));

    let mut heatmap = Vec::with_capacity(HEATMAP_WINDOW_DAYS as usize);
    for offset in 0..HEATMAP_WINDOW_DAYS {
        let day = add_days_iso(&window_start, offset);
        let count = count_by_day.get(&day).map(|(c, _)| *c).unwrap_or(0.0);
        let weekday = weekday_of(&day);
        let intensity =
            profilestats_rs::port::heatmap_intensity(count, active_counts.clone())
                .unwrap_or(0.0)
                .max(0.0);
        heatmap.push(json!({
            "day": day,
            "count": count,
            "weekday": weekday,
            "intensity": intensity,
        }));
    }
    heatmap
}

// ── Shared row sources ──────────────────────────────────────────────────────

/// Native user prompts (live + deleted tombstones), `createdAt`-described.
fn prompt_rows(conn: &Connection, from: Option<&str>, to: Option<&str>) -> Vec<Value> {
    let range = |col: &str| match (from, to) {
        (Some(f), Some(t)) => format!(" AND {col} >= '{f}' AND {col} < '{t}'"),
        _ => String::new(),
    };
    let mut out = query_rows(
        conn,
        &format!(
            "SELECT m.created_at AS createdAt, m.thread_id AS threadId, t.project_id AS projectId, \
             p.title AS projectTitle \
             FROM projection_thread_messages m \
             JOIN projection_threads t ON t.thread_id = m.thread_id \
             LEFT JOIN projection_projects p ON p.project_id = t.project_id \
             WHERE m.role = 'user' AND m.source = 'native' \
               AND (m.dispatch_origin IS NULL OR m.dispatch_origin = 'user'){}",
            range("m.created_at")
        ),
    );
    out.extend(query_rows(
        conn,
        &format!(
            "SELECT d.created_at AS createdAt, d.thread_id AS threadId, d.project_id AS projectId, \
             p.title AS projectTitle \
             FROM profile_stats_deleted_prompts d \
             LEFT JOIN projection_projects p ON p.project_id = d.project_id \
             WHERE 1{}",
            range("d.created_at")
        ),
    ));
    out
}

fn coalesce_present(values: &[Option<&Value>]) -> Value {
    for value in values.iter().flatten() {
        if !value.is_null() {
            return (*value).clone();
        }
    }
    Value::Null
}

fn object_field<'a>(
    object: Option<&'a serde_json::Map<String, Value>>,
    key: &str,
) -> Option<&'a Value> {
    object.and_then(|map| map.get(key))
}

/// `CASE WHEN json_type(options) = 'array' THEN (SELECT ... json_each ORDER BY
/// reasoningEffort THEN effort LIMIT 1) ELSE COALESCE(options.reasoningEffort,
/// options.effort) END` from upstream `queryTurnInsights`.
fn reasoning_option_value(options: Option<&Value>) -> Value {
    match options {
        Some(Value::Array(items)) => {
            let find = |id: &str| {
                items.iter().find_map(|entry| {
                    let Value::Object(map) = entry else {
                        return None;
                    };
                    if map.get("id").and_then(Value::as_str) == Some(id) {
                        Some(map.get("value").cloned().unwrap_or(Value::Null))
                    } else {
                        None
                    }
                })
            };
            find("reasoningEffort")
                .or_else(|| find("effort"))
                .unwrap_or(Value::Null)
        }
        Some(Value::Object(map)) => map
            .get("reasoningEffort")
            .filter(|value| !value.is_null())
            .or_else(|| map.get("effort").filter(|value| !value.is_null()))
            .cloned()
            .unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

struct SessionFallback {
    provider_name: Value,
    provider_instance_id: Value,
}

/// Live `thread.turn-start-requested` turn-insight rows matching upstream
/// `queryTurnInsights`: inner-joined to projected threads, filtered by the
/// pending user message's dispatch origin, and attributing provider/instance/
/// model/reasoning with the upstream payload → thread → session precedence.
fn turn_insight_rows(conn: &Connection) -> Vec<Value> {
    let mut threads: HashMap<String, Option<Value>> = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, model_selection_json AS msj FROM projection_threads",
    ) {
        let Some(thread) = s(member(&row, "threadId")).map(str::to_string) else {
            continue;
        };
        let parsed = match member(&row, "msj") {
            Value::String(text) => serde_json::from_str::<Value>(text).ok(),
            _ => None,
        };
        threads.insert(thread, parsed);
    }

    let mut sessions: HashMap<String, SessionFallback> = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, provider_name AS providerName, \
         provider_instance_id AS providerInstanceId FROM projection_thread_sessions",
    ) {
        if let Some(thread) = s(member(&row, "threadId")) {
            sessions.insert(
                thread.to_string(),
                SessionFallback {
                    provider_name: member(&row, "providerName").clone(),
                    provider_instance_id: member(&row, "providerInstanceId").clone(),
                },
            );
        }
    }

    let mut dispatch_origins: HashMap<(String, String), Value> = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, message_id AS messageId, \
         dispatch_origin AS dispatchOrigin FROM projection_thread_messages",
    ) {
        if let (Some(thread), Some(message)) = (
            s(member(&row, "threadId")),
            s(member(&row, "messageId")),
        ) {
            dispatch_origins.insert(
                (thread.to_string(), message.to_string()),
                member(&row, "dispatchOrigin").clone(),
            );
        }
    }

    let mut out = Vec::new();
    for row in query_rows(
        conn,
        "SELECT stream_id AS streamId, payload_json AS payloadJson FROM orchestration_events \
         WHERE event_type = 'thread.turn-start-requested'",
    ) {
        let payload: Value = s(member(&row, "payloadJson"))
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .unwrap_or(Value::Null);
        let payload_obj = payload.as_object();
        let thread = payload_obj
            .and_then(|map| map.get("threadId"))
            .and_then(json_scalar_text)
            .or_else(|| s(member(&row, "streamId")).map(str::to_string));
        let Some(thread) = thread else {
            continue;
        };
        let Some(thread_selection) = threads.get(&thread) else {
            continue;
        };
        if let Some(message_id) = payload_obj
            .and_then(|map| map.get("messageId"))
            .and_then(json_scalar_text)
            && let Some(origin) = dispatch_origins.get(&(thread.clone(), message_id))
            && !origin.is_null()
            && origin.as_str() != Some("user")
        {
            continue;
        }

        let payload_ms = payload_obj
            .and_then(|map| map.get("modelSelection"))
            .and_then(Value::as_object);
        let thread_ms = thread_selection.as_ref().and_then(Value::as_object);
        let session = sessions.get(&thread);
        let session_name = session.map(|entry| &entry.provider_name);
        let session_instance = session.map(|entry| &entry.provider_instance_id);
        let (provider, instance_id, model, reasoning) = if let Some(ms) = payload_ms {
            (
                coalesce_present(&[
                    object_field(Some(ms), "provider"),
                    object_field(Some(ms), "instanceId"),
                    object_field(thread_ms, "provider"),
                    object_field(thread_ms, "instanceId"),
                    session_name,
                ]),
                coalesce_present(&[
                    object_field(Some(ms), "instanceId"),
                    session_instance,
                    object_field(thread_ms, "instanceId"),
                    object_field(Some(ms), "provider"),
                    session_name,
                ]),
                object_field(Some(ms), "model")
                    .cloned()
                    .unwrap_or(Value::Null),
                reasoning_option_value(object_field(Some(ms), "options")),
            )
        } else {
            (
                coalesce_present(&[
                    object_field(thread_ms, "provider"),
                    object_field(thread_ms, "instanceId"),
                    session_name,
                ]),
                coalesce_present(&[
                    object_field(thread_ms, "instanceId"),
                    session_instance,
                    object_field(thread_ms, "provider"),
                    session_name,
                ]),
                object_field(thread_ms, "model")
                    .cloned()
                    .unwrap_or(Value::Null),
                reasoning_option_value(object_field(thread_ms, "options")),
            )
        };

        out.push(json!({
            "provider": provider,
            "instanceId": instance_id,
            "model": model,
            "reasoning": reasoning,
            "turnCount": 1.0,
        }));
    }
    out
}

/// Archived turn aggregates (`profile_stats_deleted_turns`) shaped like live
/// turn-insight rows so both can merge into the same counters.
fn deleted_turn_rows(conn: &Connection) -> Vec<Value> {
    query_rows(
        conn,
        "SELECT provider, COALESCE(provider_instance_id, provider) AS instanceId, model, reasoning, \
         turn_count AS turnCount FROM profile_stats_deleted_turns",
    )
}

/// `thread_id → model_selection_json` (parsed) for every projected thread.
fn thread_model_selections(conn: &Connection) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, model_selection_json AS msj FROM projection_threads",
    ) {
        let parsed = s(member(&row, "msj"))
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .unwrap_or(Value::Null);
        if let Some(t) = s(member(&row, "threadId")) {
            map.insert(t.to_string(), parsed);
        }
    }
    map
}

/// `thread_id|turn_id → {provider, model, instanceId, dispatchOrigin}` from
/// `thread.turn-start-requested` payloads.
fn turn_selections(conn: &Connection) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT stream_id AS threadId, payload_json AS p FROM orchestration_events \
         WHERE event_type = 'thread.turn-start-requested'",
    ) {
        let Some(thread) = s(member(&row, "threadId")).map(str::to_string) else {
            continue;
        };
        let payload: Value = s(member(&row, "p"))
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or(Value::Null);
        let turn = s(member(&payload, "turnId")).unwrap_or("");
        let ms = member(&payload, "modelSelection").clone();
        map.insert(
            format!("{thread}\u{0}{turn}"),
            json!({
                "provider": member(&ms, "provider"),
                "model": member(&ms, "model"),
                "instanceId": member(&ms, "instanceId"),
                "dispatchOrigin": member(&payload, "dispatchOrigin"),
            }),
        );
    }
    map
}

/// `thread_id → project_id` and `project_id → {title, kind, workspaceRoot}`.
fn thread_projects(conn: &Connection) -> (HashMap<String, String>, HashMap<String, Value>) {
    let mut thread_project = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS t, project_id AS p FROM projection_threads",
    ) {
        if let (Some(t), Some(p)) = (s(member(&row, "t")), s(member(&row, "p"))) {
            thread_project.insert(t.to_string(), p.to_string());
        }
    }
    let mut projects = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT project_id AS id, title, workspace_root AS workspaceRoot, kind \
         FROM projection_projects",
    ) {
        if let Some(id) = s(member(&row, "id")) {
            projects.insert(id.to_string(), row);
        }
    }
    (thread_project, projects)
}

// ── Token deltas ────────────────────────────────────────────────────────────
//
// Mirror of `profilestatsarchive_rs::aggregate_thread_token_rows`, extended to
// keep the dispatch origin and the cache-read/split counters the recap and
// usage analytics need. Rows are per-activity payloads plus `createdAt` and the
// turn model-selection fields; the ported fn itself is used for profile token
// stats, where its user-only origin filter is exactly the contract.

struct DeltaRow {
    created_at: Value,
    turn: Option<String>,
    prompt_tokens: Option<f64>,
    provider: Option<String>,
    instance_id: Option<String>,
    model: Option<String>,
    origin: String,
    tokens: f64,
    cache_tokens: f64,
    split: Option<(f64, f64, f64, f64)>, // split, cacheRead, cacheWrite, output
}

fn str_field(row: &Value, key: &str) -> Option<String> {
    member(row, key).as_str().map(str::to_string)
}

fn finite_counter(row: &Value, key: &str) -> Option<f64> {
    member(row, key).as_f64().filter(|v| v.is_finite())
}

fn non_negative_counter(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| x.is_finite() && *x >= 0.0)
}

/// `tokenAccountingVersion = 1` in upstream SQLite JSON comparisons.
fn token_accounting_version_is_one(payload: &Value) -> bool {
    match member(payload, "tokenAccountingVersion") {
        Value::Number(number) => number.as_f64().filter(|v| v.is_finite()) == Some(1.0),
        Value::Bool(flag) => *flag,
        _ => false,
    }
}

fn claude_result_observed(payload: &Value) -> bool {
    match member(payload, "claudeResultObserved") {
        Value::Null => true,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_none_or(|v| v != 0.0),
        _ => true,
    }
}

fn claude_model_usage_tokens(entry: &Value) -> f64 {
    let total = non_negative_counter(member(entry, "totalTokens")).unwrap_or(0.0);
    if total > 0.0 {
        return total;
    }
    ["inputTokens", "cacheReadInputTokens", "cacheCreationInputTokens", "outputTokens"]
        .iter()
        .map(|key| non_negative_counter(member(entry, key)).unwrap_or(0.0))
        .sum()
}

fn claude_settled_trusted(payload: &Value) -> bool {
    if !token_accounting_version_is_one(payload) {
        return false;
    }
    member(payload, "modelUsage").as_object().is_some_and(|usage| {
        usage
            .values()
            .any(|entry| entry.is_object() && claude_model_usage_tokens(entry) > 0.0)
    })
}

/// Textual form of a JSON scalar as SQLite's `json_extract` + `||` coerces it.
fn json_scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some((if *flag { "1" } else { "0" }).to_string()),
        other => Some(other.to_string()),
    }
}

/// `MIN()` over nullable text: ignore nulls; keep the lexicographically least.
fn min_opt_string(slot: &mut Option<String>, value: Option<String>) {
    if let Some(value) = value
        && slot.as_ref().is_none_or(|current| value < *current)
    {
        *slot = Some(value);
    }
}

struct ClaudeProcessStart {
    generation: String,
    started_at: Option<String>,
}

struct ClaudeRequestAccounting {
    cache_reads: HashMap<String, f64>,
    resumed_first_turns: HashSet<String>,
    turn_generations: HashMap<String, Option<String>>,
    ordered_processes: HashMap<String, Vec<ClaudeProcessStart>>,
}

/// Read-time Claude request accounting from context-window observations
/// (upstream `claude_request_*`, `claude_generation_starts`,
/// `claude_generation_turns`, `claude_resumed_first_turns`).
///
/// Each response's repeated observations count once, in the turn its first
/// observation appeared. Generation identity is `process:<processId>` when the
/// observation has a non-empty string `processId`, else
/// `legacy:<lifecycleGeneration>`, suffixed with `:<nativeSessionId>`; missing
/// or malformed metadata yields no generation. A generation that starts after
/// an earlier generation of the same thread and native session is a resume: its
/// first completed turn carries the SDK's restored cumulative `modelUsage` and
/// must be withheld.
fn claude_request_accounting(
    conn: &Connection,
    completed: &[(String, String, Option<String>)],
) -> ClaudeRequestAccounting {
    struct Observation {
        thread: String,
        turn: Option<String>,
        created_at: Option<String>,
        message_id: String,
        cache_read: f64,
        native_session_id: Option<String>,
        generation: Option<String>,
        order: usize,
    }
    let mut observations: Vec<Observation> = Vec::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, turn_id AS turnId, activity_id AS activityId, \
         created_at AS createdAt, payload_json FROM projection_thread_activities \
         WHERE kind = 'context-window.updated' \
         ORDER BY thread_id, sequence, created_at, activity_id",
    ) {
        let Some(thread) = s(member(&row, "threadId")) else {
            continue;
        };
        let Some(payload) = s(member(&row, "payload_json"))
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
        else {
            continue;
        };
        let cache = member(&payload, "claudeCache");
        if !cache.is_object() {
            continue;
        }
        let last_request = member(cache, "lastRequest");
        let message_id = json_scalar_text(member(last_request, "messageId"))
            .unwrap_or_else(|| s(member(&row, "activityId")).unwrap_or("").to_string());
        let cache_read =
            non_negative_counter(member(last_request, "cacheReadInputTokens")).unwrap_or(0.0);
        let process_id = match member(cache, "processId") {
            Value::String(value) if !value.is_empty() => Some(value.clone()),
            _ => None,
        };
        let lifecycle_generation = json_scalar_text(member(cache, "lifecycleGeneration"));
        let native_session_id = json_scalar_text(member(cache, "nativeSessionId"));
        let generation = {
            let base = match (&process_id, &lifecycle_generation) {
                (Some(process), _) => Some(format!("process:{process}")),
                (None, Some(legacy)) => Some(format!("legacy:{legacy}")),
                _ => None,
            };
            base.map(|base| {
                format!(
                    "{base}:{}",
                    native_session_id.as_deref().unwrap_or("")
                )
            })
        };
        observations.push(Observation {
            thread: thread.to_string(),
            turn: s(member(&row, "turnId")).map(str::to_string),
            created_at: s(member(&row, "createdAt")).map(str::to_string),
            message_id,
            cache_read,
            native_session_id,
            generation,
            order: observations.len(),
        });
    }

    // response_rank = 1: the first observation of each response in a thread.
    let mut first_response: HashMap<(String, String), (Option<String>, usize)> = HashMap::new();
    for observation in &observations {
        let key = (observation.thread.clone(), observation.message_id.clone());
        let order_key = (observation.created_at.clone(), observation.order);
        if first_response
            .get(&key)
            .is_none_or(|existing| order_key < *existing)
        {
            first_response.insert(key, order_key);
        }
    }

    struct TurnRequest {
        generation: Option<String>,
        native_session_id: Option<String>,
        cache_read_tokens: f64,
    }
    // claude_turn_requests: grouped by (thread, turn); MIN ignores nulls.
    let mut requests: HashMap<String, TurnRequest> = HashMap::new();
    for observation in &observations {
        let Some(turn) = observation.turn.as_deref() else {
            continue;
        };
        let response_key = (observation.thread.clone(), observation.message_id.clone());
        let Some((_, winner)) = first_response.get(&response_key) else {
            continue;
        };
        if *winner != observation.order {
            continue;
        }
        let entry = requests
            .entry(format!("{}\u{0}{turn}", observation.thread))
            .or_insert(TurnRequest {
                generation: None,
                native_session_id: None,
                cache_read_tokens: 0.0,
            });
        min_opt_string(&mut entry.generation, observation.generation.clone());
        min_opt_string(
            &mut entry.native_session_id,
            observation.native_session_id.clone(),
        );
        entry.cache_read_tokens += observation.cache_read;
    }

    // claude_generation_starts: one start per (thread, native session, generation).
    let mut starts: HashMap<(String, String, String), Option<String>> = HashMap::new();
    for observation in &observations {
        let (Some(generation), Some(native_session)) = (
            observation.generation.clone(),
            observation.native_session_id.clone(),
        ) else {
            continue;
        };
        let entry = starts
            .entry((
                observation.thread.clone(),
                native_session,
                generation,
            ))
            .or_insert(None);
        min_opt_string(entry, observation.created_at.clone());
    }

    // claude_generation_turns: completed turns joined to their generation.
    let mut generation_turns: HashMap<(String, String, String, String), Option<String>> =
        HashMap::new();
    for (thread, turn, completed_at) in completed {
        let Some(request) = requests.get(&format!("{thread}\u{0}{turn}")) else {
            continue;
        };
        let (Some(generation), Some(native_session)) = (
            request.generation.clone(),
            request.native_session_id.clone(),
        ) else {
            continue;
        };
        let entry = generation_turns
            .entry((
                thread.clone(),
                turn.clone(),
                generation,
                native_session,
            ))
            .or_insert(None);
        min_opt_string(entry, completed_at.clone());
    }

    // claude_resumed_first_turns: rank=1 turn of a generation whose start is
    // strictly after an earlier start of the same thread and native session.
    let mut first_turn_by_generation: HashMap<(String, String, String), (Option<String>, String)> =
        HashMap::new();
    for ((thread, turn, generation, native_session), completed_at) in &generation_turns {
        let key = (
            thread.clone(),
            native_session.clone(),
            generation.clone(),
        );
        let order = (completed_at.clone(), turn.clone());
        if first_turn_by_generation
            .get(&key)
            .is_none_or(|existing| order < *existing)
        {
            first_turn_by_generation.insert(key, order);
        }
    }
    let mut resumed_first_turns: HashSet<String> = HashSet::new();
    for ((thread, native_session, generation), (_, turn)) in &first_turn_by_generation {
        let Some(Some(current_started)) =
            starts.get(&(thread.clone(), native_session.clone(), generation.clone()))
        else {
            continue;
        };
        let has_earlier = starts.iter().any(|((start_thread, start_session, _), started)| {
            start_thread == thread
                && start_session == native_session
                && matches!(started, Some(at) if at < current_started)
        });
        if has_earlier {
            resumed_first_turns.insert(format!("{thread}\u{0}{turn}"));
        }
    }

    let turn_generations = requests
        .iter()
        .map(|(key, request)| (key.clone(), request.generation.clone()))
        .collect();
    let cache_reads = requests
        .into_iter()
        .map(|(key, request)| (key, request.cache_read_tokens))
        .collect();

    let mut starts_by_thread: HashMap<String, Vec<(Option<String>, String, String)>> =
        HashMap::new();
    for ((thread, native_session, generation), started_at) in starts {
        starts_by_thread
            .entry(thread)
            .or_default()
            .push((started_at, generation, native_session));
    }
    let mut ordered_processes: HashMap<String, Vec<ClaudeProcessStart>> = HashMap::new();
    for (thread, mut entries) in starts_by_thread {
        entries.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let processes = entries
            .into_iter()
            .map(
                |(started_at, generation, _native_session)| ClaudeProcessStart {
                    generation,
                    started_at,
                },
            )
            .collect();
        ordered_processes.insert(thread, processes);
    }

    ClaudeRequestAccounting {
        cache_reads,
        resumed_first_turns,
        turn_generations,
        ordered_processes,
    }
}

struct ClaudeCompletedRow {
    thread: String,
    turn: String,
    turn_id_present: bool,
    activity_id: String,
    sequence: Option<i64>,
    created_at: Value,
    payload: Value,
    ms: Value,
    fb: Value,
    provider: String,
}

struct ThreadLineage {
    creation_source: Option<String>,
    parent_thread_id: Option<String>,
}

fn thread_lineage(conn: &Connection) -> HashMap<String, ThreadLineage> {
    let mut lineage = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, creation_source AS creationSource, \
         parent_thread_id AS parentThreadId FROM projection_threads",
    ) {
        if let Some(thread) = s(member(&row, "threadId")) {
            lineage.insert(
                thread.to_string(),
                ThreadLineage {
                    creation_source: s(member(&row, "creationSource")).map(str::to_string),
                    parent_thread_id: s(member(&row, "parentThreadId")).map(str::to_string),
                },
            );
        }
    }
    lineage
}

struct ClaudeSettledResult {
    activity_id: String,
    sequence: Option<i64>,
    created_at: Option<String>,
    generation: Option<String>,
    trusted: bool,
}

struct ClaudeTimelineItem {
    created_at: Option<String>,
    is_result: bool,
    sequence: Option<i64>,
    activity_id: String,
    settlement_index: Option<usize>,
    parent_generation: Option<String>,
}

fn claude_children_in_parent(
    completed: &[ClaudeCompletedRow],
    accounting: &ClaudeRequestAccounting,
    thread_lineage: &HashMap<String, ThreadLineage>,
) -> HashSet<String> {
    let mut settled_by_thread: HashMap<String, Vec<ClaudeSettledResult>> = HashMap::new();
    for row in completed.iter().filter(|row| row.turn_id_present) {
        if !claude_result_observed(&row.payload) {
            continue;
        }
        let key = format!("{}\u{0}{}", row.thread, row.turn);
        settled_by_thread
            .entry(row.thread.clone())
            .or_default()
            .push(ClaudeSettledResult {
                activity_id: row.activity_id.clone(),
                sequence: row.sequence,
                created_at: row.created_at.as_str().map(str::to_string),
                generation: accounting.turn_generations.get(&key).cloned().flatten(),
                trusted: !accounting.resumed_first_turns.contains(&key)
                    && claude_settled_trusted(&row.payload),
            });
    }
    let mut items_by_thread: HashMap<String, Vec<ClaudeTimelineItem>> = HashMap::new();
    for (thread, rows) in settled_by_thread.iter_mut() {
        rows.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.sequence.cmp(&b.sequence))
                .then_with(|| a.activity_id.cmp(&b.activity_id))
        });
        let items = items_by_thread.entry(thread.clone()).or_default();
        for (index, row) in rows.iter().enumerate() {
            items.push(ClaudeTimelineItem {
                created_at: row.created_at.clone(),
                is_result: true,
                sequence: row.sequence,
                activity_id: row.activity_id.clone(),
                settlement_index: Some(index + 1),
                parent_generation: None,
            });
        }
    }
    for row in completed.iter().filter(|row| row.turn_id_present) {
        let Some(lineage) = thread_lineage.get(&row.thread) else {
            continue;
        };
        if lineage.creation_source.as_deref() != Some("provider_native") {
            continue;
        }
        let Some(parent_thread) = lineage.parent_thread_id.as_ref() else {
            continue;
        };
        let created_at = row.created_at.as_str().map(str::to_string);
        let mut parent_generation = None;
        if let Some(processes) = accounting.ordered_processes.get(parent_thread) {
            for process in processes {
                if process.started_at.cmp(&created_at) == std::cmp::Ordering::Greater {
                    break;
                }
                parent_generation = Some(process.generation.clone());
            }
        }
        items_by_thread
            .entry(parent_thread.clone())
            .or_default()
            .push(ClaudeTimelineItem {
                created_at: created_at.clone(),
                is_result: false,
                sequence: None,
                activity_id: row.activity_id.clone(),
                settlement_index: None,
                parent_generation,
            });
    }

    let mut children_in_parent = HashSet::new();
    for (thread, items) in items_by_thread.iter_mut() {
        items.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.is_result.cmp(&b.is_result))
                .then_with(|| a.sequence.cmp(&b.sequence))
                .then_with(|| a.activity_id.cmp(&b.activity_id))
        });
        let mut suffix_min: Vec<Option<usize>> = vec![None; items.len()];
        let mut min_settlement: Option<usize> = None;
        for index in (0..items.len()).rev() {
            if let Some(settlement_index) = items[index].settlement_index {
                min_settlement = Some(match min_settlement {
                    Some(existing) => existing.min(settlement_index),
                    None => settlement_index,
                });
            }
            suffix_min[index] = min_settlement;
        }
        for (index, item) in items.iter().enumerate() {
            if item.is_result {
                continue;
            }
            let Some(next_settlement) = suffix_min[index] else {
                continue;
            };
            let Some(settled) = settled_by_thread
                .get(thread)
                .and_then(|rows| rows.get(next_settlement - 1))
            else {
                continue;
            };
            if !settled.trusted {
                continue;
            }
            let compatible = match (&item.parent_generation, &settled.generation) {
                (None, _) | (_, None) => true,
                (Some(child), Some(parent)) => child == parent,
            };
            if compatible {
                children_in_parent.insert(item.activity_id.clone());
            }
        }
    }
    children_in_parent
}

fn thread_session_instances(conn: &Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, provider_instance_id AS providerInstanceId \
         FROM projection_thread_sessions",
    ) {
        if let (Some(thread), Some(instance)) = (
            s(member(&row, "threadId")),
            s(member(&row, "providerInstanceId")),
        ) {
            map.insert(thread.to_string(), instance.to_string());
        }
    }
    map
}

fn claude_legacy_usage(conn: &Connection) -> HashMap<String, f64> {
    let mut usage = HashMap::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, turn_id AS turnId, tokens \
         FROM profile_stats_claude_legacy_usage",
    ) {
        if let (Some(thread), Some(turn)) = (s(member(&row, "threadId")), s(member(&row, "turnId")))
        {
            usage.insert(format!("{thread}\u{0}{turn}"), n(member(&row, "tokens")));
        }
    }
    usage
}

struct ClaudeCompletionAccounting {
    completed_rows: Vec<ClaudeCompletedRow>,
    accounting: ClaudeRequestAccounting,
    claude_winner: HashMap<String, ((Option<i64>, Option<String>, String), String)>,
    claude_token_winner: HashMap<String, ((Option<i64>, Option<String>, String), String)>,
    legacy_usage: HashMap<String, f64>,
}

fn claude_completion_accounting(
    conn: &Connection,
    turn_sel: &HashMap<String, Value>,
    selections: &HashMap<String, Value>,
    lineage: &HashMap<String, ThreadLineage>,
) -> ClaudeCompletionAccounting {
    let mut completed_rows: Vec<ClaudeCompletedRow> = Vec::new();
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, turn_id AS turnId, activity_id AS activityId, \
         created_at AS createdAt, sequence, payload_json \
         FROM projection_thread_activities WHERE kind = 'turn.completed' \
         ORDER BY thread_id, sequence, created_at, activity_id",
    ) {
        let Some(thread) = s(member(&row, "threadId")).map(str::to_string) else {
            continue;
        };
        let payload = s(member(&row, "payload_json"))
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .unwrap_or_else(|| json!({}));
        let turn_id_present = !member(&row, "turnId").is_null();
        let turn = s(member(&row, "turnId")).unwrap_or("").to_string();
        let key = format!("{thread}\u{0}{turn}");
        let ms = turn_sel.get(&key).cloned().unwrap_or(Value::Null);
        let fb = selections.get(&thread).cloned().unwrap_or(Value::Null);
        let provider = match member(&payload, "provider") {
            Value::Null => None,
            Value::String(provider) => Some(provider.clone()),
            _ => Some(String::new()),
        }
        .or_else(|| str_field(&ms, "provider"))
        .or_else(|| str_field(&fb, "provider"))
        .unwrap_or_else(|| "unknown".into());
        completed_rows.push(ClaudeCompletedRow {
            thread,
            turn,
            turn_id_present,
            activity_id: s(member(&row, "activityId")).unwrap_or("").to_string(),
            sequence: member(&row, "sequence").as_i64(),
            created_at: member(&row, "createdAt").clone(),
            payload,
            ms,
            fb,
            provider,
        });
    }
    let completed_source: Vec<(String, String, Option<String>)> = completed_rows
        .iter()
        .filter(|row| row.turn_id_present)
        .map(|row| {
            (
                row.thread.clone(),
                row.turn.clone(),
                row.created_at.as_str().map(str::to_string),
            )
        })
        .collect();
    let accounting = claude_request_accounting(conn, &completed_source);
    let children_in_parent = claude_children_in_parent(&completed_rows, &accounting, lineage);
    let mut claude_winner: HashMap<String, ((Option<i64>, Option<String>, String), String)> =
        HashMap::new();
    let mut claude_token_winner: HashMap<String, ((Option<i64>, Option<String>, String), String)> =
        HashMap::new();
    for row in &completed_rows {
        if row.provider != "claudeAgent" {
            continue;
        }
        let key = format!("{}\u{0}{}", row.thread, row.turn);
        let order = (
            row.sequence,
            row.created_at.as_str().map(str::to_string),
            row.activity_id.clone(),
        );
        if claude_winner
            .get(&key)
            .is_none_or(|(existing, _)| &order > existing)
        {
            claude_winner.insert(key.clone(), (order.clone(), row.activity_id.clone()));
        }
        if row.turn_id_present && !children_in_parent.contains(&row.activity_id) {
            if claude_token_winner
                .get(&key)
                .is_none_or(|(existing, _)| &order > existing)
            {
                claude_token_winner.insert(key, (order, row.activity_id.clone()));
            }
        }
    }
    ClaudeCompletionAccounting {
        completed_rows,
        accounting,
        claude_winner,
        claude_token_winner,
        legacy_usage: claude_legacy_usage(conn),
    }
}

struct ClaudeTokenRowData {
    created_at: Value,
    provider: String,
    instance_id: String,
    model: String,
    dispatch_origin: Option<String>,
    tokens: f64,
    cache_tokens: f64,
}

fn claude_instance_id(
    ms: &Value,
    thread: &str,
    session_instances: &HashMap<String, String>,
) -> String {
    str_field(ms, "instanceId")
        .or_else(|| str_field(ms, "provider"))
        .or_else(|| session_instances.get(thread).cloned())
        .unwrap_or_else(|| "claudeAgent".to_string())
}

fn claude_token_rows_for(
    row: &ClaudeCompletedRow,
    key: &str,
    resumed_first_turns: &HashSet<String>,
    request_cache_reads: &HashMap<String, f64>,
    legacy_usage: &HashMap<String, f64>,
    session_instances: &HashMap<String, String>,
) -> Vec<ClaudeTokenRowData> {
    let version_one = token_accounting_version_is_one(&row.payload);
    let fallback_model = str_field(&row.ms, "model").unwrap_or_else(|| {
        let thread_provider = member(&row.fb, "provider");
        let same_provider = member(&row.payload, "provider").is_null()
            || member(&row.payload, "provider").as_str() == thread_provider.as_str();
        if same_provider {
            str_field(&row.fb, "model").unwrap_or_else(|| "unknown".into())
        } else {
            "unknown".into()
        }
    });
    let instance_id = claude_instance_id(&row.ms, &row.thread, session_instances);
    let dispatch_origin = str_field(&row.ms, "dispatchOrigin");
    let mut claude_models: Vec<(String, f64, f64)> = Vec::new();
    let withheld = row.provider == "claudeAgent" && resumed_first_turns.contains(key);
    if version_one && !withheld {
        if let Some(usage) = member(&row.payload, "modelUsage").as_object() {
            for (model, u) in usage {
                let tokens = claude_model_usage_tokens(u).trunc();
                if tokens <= 0.0 {
                    continue;
                }
                let cache_read = non_negative_counter(member(u, "cacheReadInputTokens"))
                    .unwrap_or(0.0)
                    .trunc()
                    .min(tokens);
                let name = if model.trim().is_empty() {
                    fallback_model.clone()
                } else {
                    model.clone()
                };
                claude_models.push((name, tokens, cache_read));
            }
        }
    }
    let mut out = Vec::new();
    if claude_models.is_empty() {
        let main_tokens = if version_one {
            non_negative_counter(member(&row.payload, "mainLoopTokens"))
                .map(|tokens| tokens.trunc())
        } else {
            None
        }
        .or_else(|| legacy_usage.get(key).copied().map(f64::trunc))
        .unwrap_or(0.0);
        if main_tokens > 0.0 {
            let main_cache = if version_one {
                non_negative_counter(member(&row.payload, "mainLoopCacheReadTokens"))
                    .map(|tokens| tokens.trunc())
            } else {
                None
            }
            .or_else(|| request_cache_reads.get(key).copied().map(f64::trunc))
            .unwrap_or(0.0);
            out.push(ClaudeTokenRowData {
                created_at: row.created_at.clone(),
                provider: "claudeAgent".into(),
                instance_id,
                model: fallback_model,
                dispatch_origin,
                tokens: main_tokens,
                cache_tokens: main_cache.min(main_tokens).max(0.0),
            });
        }
    } else {
        for (model, tokens, cache_read) in claude_models {
            out.push(ClaudeTokenRowData {
                created_at: row.created_at.clone(),
                provider: "claudeAgent".into(),
                instance_id: instance_id.clone(),
                model,
                dispatch_origin: dispatch_origin.clone(),
                tokens,
                cache_tokens: cache_read,
            });
        }
    }
    out
}

fn resolve_pm(row: &Value, fb: &Value) -> (Option<String>, Option<String>, Option<String>) {
    let stamped = str_field(row, "provider");
    let fb_provider = str_field(fb, "provider");
    let provider = stamped.clone().or_else(|| fb_provider.clone());
    let instance = str_field(row, "instanceId")
        .or_else(|| str_field(fb, "instanceId"))
        .or_else(|| provider.clone());
    let model = str_field(row, "model").or_else(|| {
        if stamped.is_none() || stamped.as_deref() == fb_provider.as_deref() {
            str_field(fb, "model")
        } else {
            None
        }
    });
    (provider, instance, model)
}

fn pm_key(sel: &(Option<String>, Option<String>, Option<String>)) -> String {
    format!(
        "{}\u{0}{}\u{0}{}",
        sel.0.as_deref().unwrap_or(""),
        sel.1.as_deref().unwrap_or(""),
        sel.2.as_deref().unwrap_or("")
    )
}

fn session_key(row: &Value) -> String {
    let id = row["usageSessionId"].as_str().unwrap_or_default();
    if row["provider"] == "codex" && let Some((session, _)) = id.split_once(':') {
        return session.into();
    }
    id.into()
}

fn counter_key(row: &Value, fb: &Value) -> String {
    let counter = str_field(row, "counterProvider").or_else(|| resolve_pm(row, fb).0);
    format!("{}\u{0}{}", counter.unwrap_or_default(), session_key(row))
}

fn cumulative_total(row: &Value) -> Option<f64> {
    finite_counter(row, "totalProcessedTokens").or_else(|| {
        let usage = &row["cumulativeUsage"];
        let total = finite_counter(row, "usedTokens")?;
        let split = finite_counter(usage, "inputTokens")? + finite_counter(usage, "outputTokens")?;
        (row["provider"] == "codex" && total == split).then_some(total)
    })
}

/// Token deltas for one thread's activity rows (already in stream order),
/// across all dispatch origins. `claudeAgent` context-window rows are skipped
// like the ported aggregate — Claude usage comes from `turn.completed`
// `modelUsage` instead.
fn token_deltas<'a>(rows: &'a [Value], fb: &Value) -> Vec<DeltaRow> {
    let non_claude: Vec<&Value> = rows
        .iter()
        .filter(|r| resolve_pm(r, fb).0.as_deref() != Some("claudeAgent"))
        .collect();

    let cumulative_pms: HashSet<String> = non_claude
        .iter()
        .filter(|r| cumulative_total(r).is_some())
        .map(|r| format!("{}\u{0}{}", pm_key(&resolve_pm(r, fb)), session_key(r)))
        .collect();

    let mut out: Vec<DeltaRow> = Vec::new();
    let mut previous_usage = HashMap::<(bool, String), &Value>::new();
    let mut push = |out: &mut Vec<DeltaRow>, row: &'a Value, delta: f64, restarted: bool, cumulative: bool| {
        let sel = resolve_pm(row, fb);
        let previous = previous_usage.insert((cumulative, counter_key(row, fb)), row);
        if delta <= 0.0 || member(row, "createdAt").is_null() {
            return;
        }
        let counter = |r: &Value, name: &str| {
            non_negative_counter(&r["cumulativeUsage"][name]).or_else(|| {
                (name == "cachedInputTokens").then(|| non_negative_counter(&r[name])).flatten()
            })
        };
        let difference = |name: &str| -> Option<f64> {
            let baseline = if restarted { 0. } else { counter(previous?, name)? };
            Some((counter(row, name)? - baseline).clamp(0., delta))
        };
        let cache = difference("cachedInputTokens").unwrap_or_default();
        let output = difference("outputTokens");
        let split = match (
            finite_counter(row, "splitTokens"),
            finite_counter(row, "splitCacheTokens"),
            finite_counter(row, "cacheWriteTokens"),
            finite_counter(row, "outputTokens"),
        ) {
            (a, b, c, d) if a.is_some() || b.is_some() || c.is_some() || d.is_some() => Some((
                a.unwrap_or(0.0),
                b.unwrap_or(0.0),
                c.unwrap_or(0.0),
                d.unwrap_or(0.0),
            )),
            _ => output.map(|output| (delta, cache, difference("cacheCreationInputTokens").unwrap_or_default(), output)),
        };
        out.push(DeltaRow {
            created_at: member(row, "createdAt").clone(),
            turn: str_field(row, "turnId"),
            prompt_tokens: output.filter(|_| cumulative && sel.0.as_deref() == Some("codex")
                && finite_counter(row, "usedTokens") == Some(delta)).map(|out| delta - out),
            provider: sel.0,
            instance_id: sel.1,
            model: sel.2,
            origin: str_field(row, "dispatchOrigin").unwrap_or_else(|| "user".to_string()),
            tokens: delta,
            cache_tokens: if cumulative { cache } else { 0. },
            split,
        });
    };

    // Cumulative `totalProcessedTokens` deltas per (counterProvider, session).
    let mut prev_total: HashMap<String, f64> = HashMap::new();
    for row in &non_claude {
        let Some(total) = cumulative_total(row) else {
            continue;
        };
        let key = counter_key(row, fb);
        let delta = match prev_total.get(&key).copied() {
            None => total,
            Some(prev) if total < prev => total,
            Some(prev) => (total - prev).max(0.0),
        };
        let restarted = prev_total.insert(key, total).is_none_or(|prev| total < prev);
        push(&mut out, row, delta, restarted, true);
    }

    // `usedTokens` deltas for provider/models that never report a cumulative
    // total.
    let mut prev_used: HashMap<String, (f64, String)> = HashMap::new();
    for row in &non_claude {
        let sel = resolve_pm(row, fb);
        let pmk = pm_key(&sel);
        if cumulative_pms.contains(&format!("{pmk}\u{0}{}", session_key(row))) {
            continue;
        }
        let Some(total) = finite_counter(row, "usedTokens") else {
            continue;
        };
        let key = counter_key(row, fb);
        let delta = match prev_used.get(&key) {
            None => total,
            Some((prev, prev_pmk)) if total < *prev && pmk != *prev_pmk => total,
            Some((prev, _)) => (total - prev).max(0.0),
        };
        let restarted = prev_used.get(&key).is_none_or(|(prev, model)| total < *prev && pmk != *model);
        prev_used.insert(key, (total, pmk));
        push(&mut out, row, delta, restarted, false);
    }
    out
}

/// Context-window activity rows joined to their turn's model selection, in
/// stream order, grouped by thread.
fn token_activity_rows(
    conn: &Connection,
    turn_sel: &HashMap<String, Value>,
    selections: &HashMap<String, Value>,
    thread_id: Option<&str>,
) -> Vec<(String, Value, Vec<Value>)> {
    let mut sql = String::from(
        "SELECT thread_id AS threadId, turn_id AS turnId, created_at AS createdAt, payload_json \
         FROM projection_thread_activities \
         WHERE kind = 'context-window.updated'",
    );
    if thread_id.is_some() {
        sql.push_str(" AND thread_id = ?1");
    }
    sql.push_str(" ORDER BY thread_id, sequence, created_at, activity_id");
    let raw = match thread_id {
        Some(id) => {
            let owned = id.to_string();
            let params: [&dyn rusqlite::ToSql; 1] = [&owned];
            query_rows_params(conn, &sql, &params)
        }
        None => query_rows(conn, &sql),
    };
    let mut by_thread: HashMap<String, Vec<Value>> = HashMap::new();
    for row in raw {
        let Some(thread) = s(member(&row, "threadId")).map(str::to_string) else {
            continue;
        };
        let mut obj = s(member(&row, "payload_json"))
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .unwrap_or(json!({}));
        if !obj.is_object() {
            obj = json!({});
        }
        obj["createdAt"] = member(&row, "createdAt").clone();
        obj["turnId"] = member(&row, "turnId").clone();
        let key = format!("{}\u{0}{}", thread, s(member(&row, "turnId")).unwrap_or(""));
        if let Some(ms) = turn_sel.get(&key) {
            // The emitting provider stays stamped on the payload; model and
            // dispatch origin come from the turn's request.
            if !s(member(&ms, "provider")).unwrap_or("").is_empty()
                && member(&obj, "provider").is_null()
            {
                obj["provider"] = member(&ms, "provider").clone();
            }
            obj["model"] = member(&ms, "model").clone();
            if let Some(iid) = s(member(&ms, "instanceId")) {
                obj["instanceId"] = json!(iid);
            }
            obj["dispatchOrigin"] = member(&ms, "dispatchOrigin").clone();
        }
        by_thread.entry(thread).or_default().push(obj);
    }
    by_thread
        .into_iter()
        .map(|(t, rows)| {
            (
                t.clone(),
                selections.get(&t).cloned().unwrap_or(Value::Null),
                rows,
            )
        })
        .collect()
}

fn origin_str(origin: &str) -> &'static str {
    match origin {
        "automation" => "automation",
        "agent" => "agent",
        _ => "user",
    }
}

// ── profile stats archive snapshot ──────────────────────────────────────────

fn archive_error(context: &str) -> impl Fn(rusqlite::Error) -> WsErr + '_ {
    move |error| err(format!("profile stats archive {context}: {error}"))
}

/// Snapshot one thread's live profile-stat aggregates into the durable
/// `profile_stats_deleted_*` tables before its projection rows are hard-deleted.
///
/// Mirrors upstream `snapshotAndPurgeThread`: the thread's existing tombstones
/// are cleared before the new snapshot so an interrupted purge can safely
/// re-run, and a thread with no stats contribution leaves no deleted-thread
/// tombstone. Returns `false` when the thread's projection row is already gone.
pub(crate) fn snapshot_thread_profile_stats(
    conn: &Connection,
    thread_id: &str,
) -> Result<bool, WsErr> {
    let thread = conn
        .query_row(
            "SELECT project_id, model_selection_json, deleted_at \
             FROM projection_threads WHERE thread_id = ?1",
            [thread_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(archive_error("thread lookup"))?;
    let Some((project_id, model_selection_json, deleted_at)) = thread else {
        return Ok(false);
    };
    let deleted_at = deleted_at.unwrap_or_else(crate::todo::iso_now_ms);

    let message_rows: Vec<(String, Option<String>, Option<String>, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT text, skills_json, mentions_json, created_at \
                 FROM projection_thread_messages \
                 WHERE thread_id = ?1 AND role = 'user' AND source = 'native' \
                   AND (dispatch_origin IS NULL OR dispatch_origin = 'user') \
                 ORDER BY created_at ASC, message_id ASC",
            )
            .map_err(archive_error("message query"))?;
        let rows = stmt
            .query_map([thread_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(archive_error("message query"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(archive_error("message rows"))?
    };

    let skill_input: Vec<Value> = message_rows
        .iter()
        .map(|(text, skills, mentions, _)| {
            json!({
                "text": text,
                "skillsJson": skills,
                "mentionsJson": mentions,
            })
        })
        .collect();
    let skill_rows = profilestats_rs::port::aggregate_profile_skill_usage_rows(
        Value::Array(skill_input),
        Value::Array(Vec::new()),
    )
    .map_err(err)?;

    let turn_events: Vec<Value> = {
        let mut stmt = conn
            .prepare(
                "SELECT e.payload_json \
                 FROM orchestration_events e \
                 LEFT JOIN projection_thread_messages m \
                   ON m.message_id = CASE WHEN json_valid(e.payload_json) \
                        THEN json_extract(e.payload_json, '$.messageId') END \
                 WHERE e.event_type = 'thread.turn-start-requested' \
                   AND (CASE WHEN json_valid(e.payload_json) \
                         THEN COALESCE(json_extract(e.payload_json, '$.threadId'), e.stream_id) \
                         ELSE e.stream_id END) = ?1 \
                   AND (m.dispatch_origin IS NULL OR m.dispatch_origin = 'user')",
            )
            .map_err(archive_error("turn query"))?;
        let rows = stmt
            .query_map([thread_id], |row| row.get::<_, String>(0))
            .map_err(archive_error("turn query"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(archive_error("turn rows"))?
            .into_iter()
            .map(|payload_json| json!({"payloadJson": payload_json}))
            .collect()
    };
    let thread_selection_json = model_selection_json
        .map(Value::String)
        .unwrap_or(Value::Null);
    let turn_rows = profilestatsarchive_rs::port::aggregate_thread_turn_snapshot_rows(
        Value::Array(turn_events),
        thread_selection_json,
    )
    .map_err(err)?;

    let turn_sel = turn_selections(conn);
    let selections = thread_model_selections(conn);
    let fallback_selection = selections.get(thread_id).cloned().unwrap_or(Value::Null);
    let mut token_rows: Vec<Value> = Vec::new();
    for (_, _, rows) in token_activity_rows(conn, &turn_sel, &selections, Some(thread_id)) {
        if let Ok(rows) = profilestatsarchive_rs::port::aggregate_thread_token_rows(
            Value::Array(rows),
            fallback_selection.clone(),
        ) {
            token_rows.extend(rows);
        }
    }
    let lineage = thread_lineage(conn);
    let session_instances = thread_session_instances(conn);
    let claude = claude_completion_accounting(conn, &turn_sel, &selections, &lineage);
    for row in claude.completed_rows.iter().filter(|row| row.thread == thread_id) {
        if row.provider != "claudeAgent" || !row.turn_id_present {
            continue;
        }
        let key = format!("{}\u{0}{}", row.thread, row.turn);
        if !claude
            .claude_token_winner
            .get(&key)
            .is_some_and(|(_, winner)| winner == &row.activity_id)
        {
            continue;
        }
        for token_row in claude_token_rows_for(
            row,
            &key,
            &claude.accounting.resumed_first_turns,
            &claude.accounting.cache_reads,
            &claude.legacy_usage,
            &session_instances,
        ) {
            if token_row
                .dispatch_origin
                .as_deref()
                .is_some_and(|origin| origin != "user")
            {
                continue;
            }
            token_rows.push(json!({
                "createdAt": token_row.created_at,
                "provider": token_row.provider,
                "instanceId": token_row.instance_id,
                "model": token_row.model,
                "tokens": token_row.tokens,
            }));
        }
    }

    let has_contribution = !message_rows.is_empty()
        || turn_rows.iter().any(|row| n(member(row, "turnCount")) > 0.0)
        || !token_rows.is_empty()
        || skill_rows.iter().any(|row| n(member(row, "runCount")) > 0.0);

    for table in [
        "profile_stats_deleted_threads",
        "profile_stats_deleted_prompts",
        "profile_stats_deleted_turns",
        "profile_stats_deleted_skills",
        "profile_stats_deleted_tokens",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE thread_id = ?1"),
            [thread_id],
        )
        .map_err(archive_error("clear"))?;
    }
    if !has_contribution {
        return Ok(true);
    }

    conn.execute(
        "INSERT INTO profile_stats_deleted_threads (thread_id, project_id, deleted_at) \
         VALUES (?1, ?2, ?3)",
        rusqlite::params![thread_id, project_id, deleted_at],
    )
    .map_err(archive_error("thread tombstone"))?;
    for (_, _, _, created_at) in &message_rows {
        conn.execute(
            "INSERT INTO profile_stats_deleted_prompts (thread_id, project_id, created_at) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![thread_id, project_id, created_at],
        )
        .map_err(archive_error("prompts"))?;
    }
    for row in &turn_rows {
        conn.execute(
            "INSERT INTO profile_stats_deleted_turns \
             (thread_id, provider, provider_instance_id, model, reasoning, turn_count) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                thread_id,
                member(row, "provider").as_str(),
                member(row, "instanceId").as_str(),
                member(row, "model").as_str(),
                member(row, "reasoning").as_str(),
                n(member(row, "turnCount")),
            ],
        )
        .map_err(archive_error("turns"))?;
    }
    for row in &skill_rows {
        let Some(name) = member(row, "name").as_str() else {
            continue;
        };
        let Some(kind) = member(row, "kind").as_str() else {
            continue;
        };
        let run_count = n(member(row, "runCount"));
        if run_count <= 0.0 {
            continue;
        }
        conn.execute(
            "INSERT INTO profile_stats_deleted_skills (thread_id, name, kind, run_count) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![thread_id, name, kind, run_count],
        )
        .map_err(archive_error("skills"))?;
    }
    let digest = sessions::archive_digest(conn, thread_id);
    for row in &token_rows {
        let Some(created_at) = member(row, "createdAt").as_str() else {
            continue;
        };
        let provider = member(row, "provider").as_str();
        let version = (provider == Some("claudeAgent")).then_some(1i64);
        conn.execute(
            "INSERT INTO profile_stats_deleted_tokens \
             (thread_id, created_at, provider, provider_instance_id, model, tokens, \
              token_accounting_version, antigravity_session_digest) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                thread_id,
                created_at,
                provider,
                member(row, "instanceId").as_str(),
                member(row, "model").as_str(),
                n(member(row, "tokens")),
                version,
                digest.as_deref().filter(|_| provider == Some("antigravity")),
            ],
        )
        .map_err(archive_error("tokens"))?;
    }
    Ok(true)
}

// ── thread purge fence + atomic cleanup ─────────────────────────────────────

const PROVIDER_COMMAND_REACTOR_CONSUMER: &str = "provider-command-reactor.v1";

const PROVIDER_INTENT_EVENT_TYPES: &[&str] = &[
    "thread.created",
    "thread.deleted",
    "thread.archived",
    "thread.unarchived",
    "thread.meta-updated",
    "thread.session-set",
    "thread.runtime-mode-set",
    "thread.interaction-mode-set",
    "thread.turn-queued",
    "thread.turn-start-requested",
    "thread.claude-cache-response-requested",
    "thread.goal-continuation-requested",
    "thread.turn-interrupt-requested",
    "thread.task-stop-requested",
    "thread.task-background-requested",
    "thread.approval-response-requested",
    "thread.user-input-response-requested",
    "thread.conversation-rollback-requested",
    "thread.message-edit-resend-requested",
    "thread.session-stop-requested",
];

fn is_provider_intent_event_type(event_type: &str) -> bool {
    PROVIDER_INTENT_EVENT_TYPES.contains(&event_type)
}

/// Upstream `hasThreadPurgeFence`: hard deletion is refused while unresolved
/// provider delivery evidence or a queued/promoting send can still replay.
pub(crate) fn has_thread_purge_fence(
    conn: &Connection,
    thread_id: &str,
) -> Result<bool, WsErr> {
    let durable: i64 = conn
        .query_row(
            "SELECT CASE WHEN
               EXISTS (
                 SELECT 1 FROM orchestration_event_deliveries
                 WHERE consumer_name = ?2
                   AND thread_id = ?1
                   AND state IN ('inflight', 'retry', 'dead', 'uncertain')
               )
               OR EXISTS (
                 SELECT 1 FROM queued_turn_promotions
                 WHERE thread_id = ?1
                   AND state IN ('queued', 'promoting')
               )
             THEN 1 ELSE 0 END",
            rusqlite::params![thread_id, PROVIDER_COMMAND_REACTOR_CONSUMER],
            |row| row.get(0),
        )
        .map_err(archive_error("purge fence"))?;
    if durable == 1 {
        return Ok(true);
    }
    let mut stmt = conn
        .prepare(
            "SELECT e.event_type FROM orchestration_events e
             WHERE e.sequence > COALESCE((
               SELECT last_acked_sequence FROM orchestration_consumer_state
               WHERE consumer_name = ?2
             ), 0)
               AND e.aggregate_kind = 'thread'
               AND (
                 e.stream_id = ?1
                 OR (CASE WHEN json_valid(e.payload_json)
                          THEN json_extract(e.payload_json, '$.threadId') END) = ?1
               )",
        )
        .map_err(archive_error("purge fence events"))?;
    let mut rows = stmt
        .query(rusqlite::params![thread_id, PROVIDER_COMMAND_REACTOR_CONSUMER])
        .map_err(archive_error("purge fence events"))?;
    while let Some(row) = rows.next().map_err(archive_error("purge fence events"))? {
        let event_type: String = row.get(0).map_err(archive_error("purge fence events"))?;
        if is_provider_intent_event_type(&event_type) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Upstream `redactCreationPlanForPurgedCaller`: keep only recovery-safe
/// worktree ownership evidence for a live gateway operation whose caller is
/// purged, dropping the caller's workspace path for local environments.
fn redact_creation_plan_for_purged_caller(
    plan_json: &str,
    operation_id: &str,
) -> Result<String, WsErr> {
    let parsed: Value = serde_json::from_str(plan_json)
        .map_err(|e| err(format!("gateway creation plan JSON: {e}")))?;
    let Value::Array(entries) = parsed else {
        return Err(err("Stored gateway creation plan is not an array."));
    };
    let mut out = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(record) = entry.as_object() else {
            return Err(err(format!(
                "Stored gateway creation plan entry {index} is invalid."
            )));
        };
        let Some(ids) = record.get("ids").and_then(Value::as_object) else {
            return Err(err(format!(
                "Stored gateway creation plan entry {index} has no deterministic ids."
            )));
        };
        let ids_valid = ids.get("threadId").and_then(Value::as_str).is_some()
            && ids.get("compensateCommandId").and_then(Value::as_str).is_some();
        if !ids_valid {
            return Err(err(format!(
                "Stored gateway creation plan entry {index} has no deterministic ids."
            )));
        }
        let incomplete = || {
            err(format!(
                "Stored gateway creation plan entry {index} is incomplete."
            ))
        };
        let workspace_root = record
            .get("workspaceRoot")
            .and_then(Value::as_str)
            .ok_or_else(&incomplete)?;
        let environment = record
            .get("environment")
            .and_then(Value::as_str)
            .filter(|value| *value == "local" || *value == "worktree")
            .ok_or_else(&incomplete)?;
        if let Some(value) = record.get("worktreeRef") {
            if !value.is_null() && !value.is_string() {
                return Err(incomplete());
            }
        }
        let new_branch = match record.get("newBranch") {
            Some(value @ (Value::String(_) | Value::Null)) => value.clone(),
            _ => return Err(incomplete()),
        };
        let planned_path = match record.get("plannedWorktreePath") {
            Some(value @ (Value::String(_) | Value::Null)) => value.clone(),
            _ => return Err(incomplete()),
        };
        let ownership_preflight =
            record.get("ownershipPreflightPassed") == Some(&Value::Bool(true));
        let worktree_ownership = match record.get("worktreeOwnership").and_then(Value::as_object) {
            Some(ownership) => {
                let valid = ownership.get("operationId").and_then(Value::as_str)
                    == Some(operation_id)
                    && ownership.get("path").and_then(Value::as_str).is_some()
                    && ownership.get("path") == Some(&planned_path)
                    && ownership.get("branch") == Some(&new_branch)
                    && matches!(
                        ownership.get("branch"),
                        Some(Value::String(_)) | Some(Value::Null)
                    )
                    && ownership.get("token").and_then(Value::as_str).is_some()
                    && ownership.get("gitDir").and_then(Value::as_str).is_some()
                    && ownership.get("head").and_then(Value::as_str).is_some()
                    && matches!(
                        ownership.get("stateHash"),
                        None | Some(Value::String(_))
                    )
                    && ownership.get("recordedAt").and_then(Value::as_str).is_some();
                if valid {
                    let mut obj = serde_json::Map::new();
                    for key in ["operationId", "path", "branch", "token", "gitDir", "head"] {
                        obj.insert(key.to_string(), ownership[key].clone());
                    }
                    if let Some(state_hash) = ownership.get("stateHash").filter(|v| v.is_string())
                    {
                        obj.insert("stateHash".into(), state_hash.clone());
                    }
                    obj.insert("recordedAt".into(), ownership["recordedAt"].clone());
                    Value::Object(obj)
                } else {
                    Value::Null
                }
            }
            None => Value::Null,
        };
        let mut obj = serde_json::Map::new();
        obj.insert(
            "workspaceRoot".into(),
            Value::String(if environment == "worktree" {
                workspace_root.to_string()
            } else {
                String::new()
            }),
        );
        obj.insert(
            "environment".into(),
            Value::String(environment.to_string()),
        );
        if let Some(worktree_ref) = record
            .get("worktreeRef")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            obj.insert("worktreeRef".into(), Value::String(worktree_ref.to_string()));
        }
        obj.insert("newBranch".into(), new_branch);
        obj.insert("plannedWorktreePath".into(), planned_path);
        obj.insert(
            "ownershipPreflightPassed".into(),
            Value::Bool(ownership_preflight),
        );
        obj.insert("worktreeOwnership".into(), worktree_ownership);
        let mut deterministic_ids = serde_json::Map::new();
        deterministic_ids.insert("threadId".to_string(), ids["threadId"].clone());
        deterministic_ids.insert(
            "compensateCommandId".to_string(),
            ids["compensateCommandId"].clone(),
        );
        obj.insert("ids".into(), Value::Object(deterministic_ids));
        out.push(Value::Object(obj));
    }
    Ok(Value::Array(out).to_string())
}

/// Archive background-origin token deltas into `usage_analytics_deleted_tokens`
/// before the thread's live activities disappear. Mirrors upstream's
/// thread-scoped `tokenDeltaCtes` insert.
fn archive_usage_analytics_for_thread(
    conn: &Connection,
    thread_id: &str,
    project_id: Option<&str>,
) -> Result<(), WsErr> {
    conn.execute(
        "DELETE FROM usage_analytics_deleted_tokens WHERE thread_id = ?1",
        [thread_id],
    )
    .map_err(archive_error("analytics clear"))?;
    let has_background_message: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projection_thread_messages
             WHERE thread_id = ?1 AND dispatch_origin IN ('automation', 'agent'))",
            [thread_id],
            |row| row.get(0),
        )
        .map_err(archive_error("analytics origin check"))?;
    if has_background_message == 0 {
        return Ok(());
    }

    let turn_sel = turn_selections(conn);
    let selections = thread_model_selections(conn);
    let mut grouped: BTreeMap<(String, String, String, String), f64> = BTreeMap::new();
    let mut add_row = |created_at: Option<String>,
                       origin: &str,
                       provider: Option<String>,
                       model: Option<String>,
                       tokens: f64| {
        if !matches!(origin, "automation" | "agent") || tokens <= 0.0 {
            return;
        }
        let Some(created_at) = created_at.filter(|value| !value.is_empty()) else {
            return;
        };
        let provider = provider
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let model = model
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        *grouped
            .entry((created_at, origin.to_string(), provider, model))
            .or_insert(0.0) += tokens;
    };
    for (_, fallback, rows) in token_activity_rows(conn, &turn_sel, &selections, Some(thread_id)) {
        for delta in token_deltas(&rows, &fallback) {
            add_row(
                s(&delta.created_at).map(str::to_string),
                &delta.origin,
                delta.provider,
                delta.model,
                delta.tokens,
            );
        }
    }
    let lineage = thread_lineage(conn);
    let session_instances = thread_session_instances(conn);
    let claude = claude_completion_accounting(conn, &turn_sel, &selections, &lineage);
    for row in claude.completed_rows.iter().filter(|row| row.thread == thread_id) {
        if row.provider != "claudeAgent" || !row.turn_id_present {
            continue;
        }
        let key = format!("{}\u{0}{}", row.thread, row.turn);
        if !claude
            .claude_token_winner
            .get(&key)
            .is_some_and(|(_, winner)| winner == &row.activity_id)
        {
            continue;
        }
        for token_row in claude_token_rows_for(
            row,
            &key,
            &claude.accounting.resumed_first_turns,
            &claude.accounting.cache_reads,
            &claude.legacy_usage,
            &session_instances,
        ) {
            add_row(
                s(&token_row.created_at).map(str::to_string),
                token_row.dispatch_origin.as_deref().unwrap_or("user"),
                Some(token_row.provider),
                Some(token_row.model),
                token_row.tokens,
            );
        }
    }
    let digest = sessions::archive_digest(conn, thread_id);
    for ((created_at, origin, provider, model), tokens) in grouped {
        conn.execute(
            "INSERT INTO usage_analytics_deleted_tokens \
             (thread_id, project_id, created_at, dispatch_origin, provider, model, tokens, antigravity_session_digest) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![thread_id, project_id, created_at, origin, provider, model, tokens,
                digest.as_deref().filter(|_| provider == "antigravity")],
        )
        .map_err(archive_error("analytics insert"))?;
    }
    Ok(())
}

/// Snapshot stats and atomically remove every row a thread owns, mirroring
/// upstream `snapshotAndPurgeThread`. Returns `false` when the thread row is
/// already gone or a purge fence defers it; callers run this inside a
/// transaction so any failure rolls back every write.
pub(crate) fn purge_thread_with_stats_snapshot(
    conn: &Connection,
    thread_id: &str,
) -> Result<bool, WsErr> {
    let thread: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT project_id, deleted_at FROM projection_threads WHERE thread_id = ?1",
            [thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(archive_error("thread lookup"))?;
    let Some((project_id, deleted_at)) = thread else {
        return Ok(false);
    };
    if has_thread_purge_fence(conn, thread_id)? {
        return Ok(false);
    }
    let deleted_at = deleted_at.unwrap_or_else(crate::todo::iso_now_ms);
    if !snapshot_thread_profile_stats(conn, thread_id)? {
        return Ok(false);
    }
    archive_usage_analytics_for_thread(conn, thread_id, project_id.as_deref())?;

    conn.execute(
        "DELETE FROM orchestration_event_deliveries \
         WHERE consumer_name = ?2 AND thread_id = ?1 AND state = 'succeeded'",
        rusqlite::params![thread_id, PROVIDER_COMMAND_REACTOR_CONSUMER],
    )
    .map_err(archive_error("deliveries"))?;
    conn.execute(
        "DELETE FROM queued_turn_promotions \
         WHERE thread_id = ?1 AND state IN ('promoted', 'cancelled')",
        [thread_id],
    )
    .map_err(archive_error("queued promotions"))?;
    conn.execute(
        "UPDATE external_mcp_tasks SET status = 'failed', updated_at = ?2 \
         WHERE thread_id = ?1 AND status IN ('planned', 'created')",
        rusqlite::params![thread_id, deleted_at],
    )
    .map_err(archive_error("external mcp tasks"))?;
    conn.execute(
        "DELETE FROM agent_gateway_operations \
         WHERE caller_thread_id = ?1 AND status IN ('reserved', 'completed', 'failed')",
        [thread_id],
    )
    .map_err(archive_error("gateway operations"))?;
    let live_gateway_operations: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT operation_id, plan_json FROM agent_gateway_operations \
                 WHERE caller_thread_id = ?1 AND status IN ('dispatching', 'compensating')",
            )
            .map_err(archive_error("gateway operations"))?;
        let rows = stmt
            .query_map([thread_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(archive_error("gateway operations"))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(archive_error("gateway operations"))?
    };
    for (operation_id, plan_json) in live_gateway_operations {
        let redacted = redact_creation_plan_for_purged_caller(&plan_json, &operation_id)?;
        conn.execute(
            "UPDATE agent_gateway_operations \
             SET plan_json = ?2, \
                 caller_thread_id = 'purged-thread:' || operation_id, \
                 caller_turn_id = 'purged-turn:' || operation_id, \
                 request_id = operation_id, \
                 fingerprint = operation_id, \
                 result_json = NULL, \
                 error_json = NULL, \
                 resume_context_json = NULL, \
                 caller_purged_at = ?3, \
                 updated_at = ?3 \
             WHERE operation_id = ?1 AND status IN ('dispatching', 'compensating')",
            rusqlite::params![operation_id, redacted, deleted_at],
        )
        .map_err(archive_error("gateway operation redact"))?;
    }
    conn.execute(
        "DELETE FROM orchestration_events \
         WHERE aggregate_kind = 'thread' \
           AND (stream_id = ?1 \
             OR (CASE WHEN json_valid(payload_json) \
                      THEN json_extract(payload_json, '$.threadId') END) = ?1)",
        [thread_id],
    )
    .map_err(archive_error("events"))?;
    for table in [
        "checkpoint_diff_blobs",
        "provider_session_runtime",
        "project_import_history",
        "projection_pending_interactions",
        "projection_thread_activities",
        "profile_stats_claude_legacy_usage",
        "projection_thread_messages",
        "message_text_segments",
        "message_text_chunks",
        "projection_thread_proposed_plans",
        "projection_thread_sessions",
        "projection_turns",
        "provider_runtime_events",
        "provider_runtime_open_turns",
    ] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE thread_id = ?1"),
            [thread_id],
        )
        .map_err(archive_error("row delete"))?;
    }
    conn.execute(
        "UPDATE automation_runs \
         SET status = 'interrupted', \
             error = 'Automation run was interrupted because its thread was deleted.', \
             result_json = ?2, \
             finished_at = COALESCE(finished_at, ?3), \
             updated_at = ?3, \
             lease_expires_at = NULL, \
             claimed_by = NULL \
         WHERE thread_id = ?1 \
           AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted', 'skipped')",
        rusqlite::params![
            thread_id,
            r#"{"outcome":"needs-attention","summary":"Automation run was interrupted because its thread was deleted.","severity":"warning","unread":true,"archivedAt":null}"#,
            deleted_at
        ],
    )
    .map_err(archive_error("automation runs"))?;
    conn.execute(
        "DELETE FROM projection_threads WHERE thread_id = ?1",
        [thread_id],
    )
    .map_err(archive_error("thread delete"))?;
    Ok(true)
}

// ── stats.getProfileStats ───────────────────────────────────────────────────

fn get_profile_stats(payload: &Value) -> Result<Value, WsErr> {
    let offset = n(member(payload, "utcOffsetMinutes"));
    // The ported modifier pins the same local-day math `local_day` applies.
    let _modifier =
        profilestats_rs::port::sqlite_modifier_from_utc_offset_minutes(offset).map_err(err)?;
    let Some(state) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    let conn = &state.conn;
    let (today, _) = local_day(now_ms(), offset);

    // Activity: prompts per local day (live + deleted).
    let prompts = prompt_rows(conn, None, None);
    let mut day_counts: HashMap<String, (f64, i64)> = HashMap::new();
    let mut hour_counts: HashMap<i64, f64> = HashMap::new();
    for row in &prompts {
        let ms = date_parse_ms(member(row, "createdAt"));
        if !ms.is_finite() {
            // SQLite yields a NULL day and a NULL hour for unparsable timestamps;
            // num(NULL) attributes them to hour 0 while the prompt still counts.
            *hour_counts.entry(0).or_default() += 1.0;
            continue;
        }
        let (day, weekday) = local_day(ms, offset);
        day_counts.entry(day).or_insert((0.0, weekday)).0 += 1.0;
        let local_ms = ms + offset * 60_000.0;
        let hour = ((local_ms / 3_600_000.0).floor() as i64).rem_euclid(24);
        *hour_counts.entry(hour).or_default() += 1.0;
    }
    let total_prompts = prompts.len() as f64;
    let total_threads = query_count(conn, "SELECT COUNT(*) FROM projection_threads")
        + query_count(conn, "SELECT COUNT(*) FROM profile_stats_deleted_threads");

    let heatmap = build_heatmap(&day_counts, &today);
    let mut active_days: Vec<String> = day_counts
        .iter()
        .filter(|(_, (count, _))| *count > 0.0)
        .map(|(day, _)| day.clone())
        .collect();
    active_days.sort();
    let (current, longest) = compute_streaks(&active_days, &today);

    // Provider/model usage from live turn-start events + deleted aggregates.
    let mut turn_rows = turn_insight_rows(conn);
    turn_rows.extend(deleted_turn_rows(conn));
    struct ProviderModelCount {
        provider: Option<String>,
        instance_id: Option<String>,
        model: Option<String>,
        count: f64,
    }
    let mut provider_model_rows: Vec<ProviderModelCount> = Vec::new();
    let mut provider_model_index: HashMap<(Option<String>, Option<String>, Option<String>), usize> =
        HashMap::new();
    let mut reasoning_rows: Vec<(String, f64)> = Vec::new();
    let mut reasoning_index: HashMap<String, usize> = HashMap::new();
    for row in &turn_rows {
        let count = num_or_zero(member(row, "turnCount"));
        let raw_provider = non_empty_string(member(row, "provider"));
        let model = non_empty_string(member(row, "model"));
        let provider_kind = normalized_provider_kind(raw_provider.as_deref(), model.as_deref());
        let provider = if provider_kind == "unknown" {
            raw_provider.clone()
        } else {
            Some(provider_kind.clone())
        };
        let instance_id = non_empty_string(member(row, "instanceId"))
            .or_else(|| raw_provider.clone())
            .or_else(|| {
                (provider_kind != "unknown").then(|| provider_kind.clone())
            });
        let key = (provider.clone(), instance_id.clone(), model.clone());
        match provider_model_index.get(&key) {
            Some(&index) => provider_model_rows[index].count += count,
            None => {
                provider_model_index.insert(key, provider_model_rows.len());
                provider_model_rows.push(ProviderModelCount {
                    provider,
                    instance_id,
                    model,
                    count,
                });
            }
        }
        if let Some(reasoning) = non_empty_string(member(row, "reasoning")) {
            match reasoning_index.get(&reasoning) {
                Some(&index) => reasoning_rows[index].1 += count,
                None => {
                    reasoning_index.insert(reasoning.clone(), reasoning_rows.len());
                    reasoning_rows.push((reasoning, count));
                }
            }
        }
    }
    provider_model_rows.sort_by(|a, b| {
        b.count
            .total_cmp(&a.count)
            .then_with(|| {
                compare_text(
                    a.provider.as_deref().unwrap_or(""),
                    b.provider.as_deref().unwrap_or(""),
                )
            })
            .then_with(|| {
                compare_text(
                    a.instance_id.as_deref().unwrap_or(""),
                    b.instance_id.as_deref().unwrap_or(""),
                )
            })
            .then_with(|| {
                compare_text(
                    a.model.as_deref().unwrap_or(""),
                    b.model.as_deref().unwrap_or(""),
                )
            })
    });
    reasoning_rows.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| compare_text(&a.0, &b.0))
    });
    let total_model_turns: f64 = provider_model_rows
        .iter()
        .fold(0.0, |sum, row| sum + row.count);
    let provider_models: Vec<Value> = provider_model_rows
        .iter()
        .take(8)
        .map(|row| {
            let provider =
                normalized_provider_kind(row.provider.as_deref(), row.model.as_deref());
            let instance_id = normalize_provider_instance_id(row.instance_id.as_deref());
            let model = row.model.clone().unwrap_or_else(|| "unknown".into());
            json!({
                "provider": provider,
                "instanceId": instance_id,
                "model": model,
                "turnCount": row.count,
                "percent": percent1(row.count, total_model_turns),
            })
        })
        .collect();

    let mut provider_turn_counts: Vec<(String, f64)> = Vec::new();
    let mut provider_turn_index: HashMap<String, usize> = HashMap::new();
    for row in &provider_model_rows {
        let provider = normalized_provider_kind(row.provider.as_deref(), row.model.as_deref());
        if provider == "unknown" {
            continue;
        }
        match provider_turn_index.get(&provider) {
            Some(&index) => provider_turn_counts[index].1 += row.count,
            None => {
                provider_turn_index.insert(provider.clone(), provider_turn_counts.len());
                provider_turn_counts.push((provider, row.count));
            }
        }
    }
    let total_known_provider_turns: f64 = provider_turn_counts
        .iter()
        .fold(0.0, |sum, p| sum + p.1);
    let mut top_provider: Option<String> = None;
    let mut top_provider_turns = 0.0;
    for (provider, count) in &provider_turn_counts {
        if *count > top_provider_turns {
            top_provider = Some(provider.clone());
            top_provider_turns = *count;
        }
    }
    let top_provider_percent = match &top_provider {
        Some(_) if total_known_provider_turns > 0.0 => {
            Some(percent1(top_provider_turns, total_known_provider_turns))
        }
        _ => None,
    };

    let total_reasoned_selections: f64 = reasoning_rows
        .iter()
        .fold(0.0, |sum, row| sum + row.1);
    let top_reasoning_row = reasoning_rows.first();
    let top_reasoning = top_reasoning_row.map(|row| row.0.clone());
    let top_reasoning_percent = match top_reasoning_row {
        Some(row) if total_reasoned_selections > 0.0 => {
            Some(percent1(row.1, total_reasoned_selections))
        }
        _ => None,
    };

    // Skills: message skill/mention references + deleted aggregates.
    let skill_rows = query_rows(
        conn,
        "SELECT skills_json AS skillsJson, text, mentions_json AS mentionsJson \
         FROM projection_thread_messages",
    );
    let archived_skills = query_rows(
        conn,
        "SELECT name, kind, run_count AS runCount FROM profile_stats_deleted_skills",
    );
    let all_skills = profilestats_rs::port::aggregate_profile_skill_usage_rows(
        Value::Array(skill_rows),
        Value::Array(archived_skills),
    )
    .unwrap_or_default();
    let skills_explored = all_skills.len();
    let total_skills_used: f64 = all_skills
        .iter()
        .fold(0.0, |sum, skill| sum + n(member(skill, "runCount")));
    let skills: Vec<Value> = all_skills
        .iter()
        .take(SKILL_RESULT_LIMIT)
        .cloned()
        .collect();
    let most_used_skill = skills.first().cloned().unwrap_or(Value::Null);

    // Most worked real project.
    let (thread_project, projects) = thread_projects(conn);
    struct ProjectTally {
        prompt_count: f64,
        threads: HashSet<String>,
        active_days: HashSet<String>,
        last_worked_at: Option<String>,
    }
    let mut per_project: HashMap<String, ProjectTally> = HashMap::new();
    for row in &prompts {
        let pid = s(member(row, "projectId"))
            .map(str::to_string)
            .or_else(|| s(member(row, "threadId")).and_then(|t| thread_project.get(t).cloned()));
        let Some(pid) = pid else {
            continue;
        };
        let Some(project) = projects.get(&pid) else {
            continue;
        };
        if s(member(project, "kind")) != Some("project") {
            continue;
        }
        let tally = per_project.entry(pid).or_insert_with(|| ProjectTally {
            prompt_count: 0.0,
            threads: HashSet::new(),
            active_days: HashSet::new(),
            last_worked_at: None,
        });
        tally.prompt_count += 1.0;
        if let Some(thread) = s(member(row, "threadId")) {
            tally.threads.insert(thread.to_string());
        }
        let ms = date_parse_ms(member(row, "createdAt"));
        if ms.is_finite() {
            tally.active_days.insert(local_day(ms, offset).0);
        }
        if let Some(created_at) = s(member(row, "createdAt"))
            && tally
                .last_worked_at
                .as_deref()
                .is_none_or(|current| created_at > current)
        {
            tally.last_worked_at = Some(created_at.to_string());
        }
    }
    let mut best_project_key: Option<String> = None;
    for pid in per_project.keys() {
        let Some(candidate) = per_project.get(pid) else {
            continue;
        };
        let candidate_title = projects
            .get(pid)
            .and_then(|project| s(member(project, "title")));
        let better = match &best_project_key {
            None => true,
            Some(best_pid) => {
                let Some(best) = per_project.get(best_pid) else {
                    continue;
                };
                let best_title = projects
                    .get(best_pid)
                    .and_then(|project| s(member(project, "title")));
                let order = best
                    .prompt_count
                    .total_cmp(&candidate.prompt_count)
                    .then_with(|| {
                        (best.active_days.len() as f64)
                            .total_cmp(&(candidate.active_days.len() as f64))
                    })
                    .then_with(|| {
                        best.last_worked_at
                            .as_deref()
                            .cmp(&candidate.last_worked_at.as_deref())
                    })
                    .then_with(|| candidate_title.cmp(&best_title))
                    .then_with(|| pid.as_str().cmp(best_pid.as_str()));
                order == Ordering::Less
            }
        };
        if better {
            best_project_key = Some(pid.clone());
        }
    }
    let best_project = best_project_key
        .and_then(|pid| {
            let project = projects.get(&pid)?;
            let tally = per_project.get(&pid)?;
            let project_id = non_empty_string(&Value::String(pid.clone()))?;
            let title = non_empty_string(member(project, "title"))?;
            let workspace_root = non_empty_string(member(project, "workspaceRoot"))?;
            let last_worked_at = non_empty_string(&Value::String(
                tally.last_worked_at.clone().unwrap_or_default(),
            ))?;
            Some(json!({
                "projectId": project_id,
                "title": title,
                "workspaceRoot": workspace_root,
                "promptCount": tally.prompt_count,
                "threadCount": tally.threads.len() as f64,
                "activeDays": tally.active_days.len() as f64,
                "lastWorkedAt": last_worked_at,
            }))
        })
        .unwrap_or(Value::Null);

    // Identity from $HOME.
    let home = std::env::var("HOME").unwrap_or_default();
    let base = home
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    let base = if base.is_empty() {
        "synara".to_string()
    } else {
        base
    };
    let initials = derive_initials(&base);

    // Active hours: single highest local-hour bucket (lowest hour wins ties).
    let total_hour_turns: f64 = hour_counts.values().fold(0.0, |sum, count| sum + count);
    let mut best_hour: Option<i64> = None;
    let mut best_hour_count = 0.0;
    if total_hour_turns > 0.0 {
        for hour in 0..24i64 {
            let count = hour_counts.get(&hour).copied().unwrap_or(0.0);
            if count > best_hour_count {
                best_hour = Some(hour);
                best_hour_count = count;
            }
        }
    }
    let active_hours = match best_hour {
        Some(hour) => json!({
            "startHour": hour,
            "endHour": Value::Null,
            "turnCount": best_hour_count,
            "label": format!("{} · {}", format_hour(hour), arc_name(hour)),
        }),
        None => json!({
            "startHour": Value::Null,
            "endHour": Value::Null,
            "turnCount": 0,
            "label": Value::Null,
        }),
    };

    let prompts_today = day_counts.get(&today).map(|d| d.0).unwrap_or(0.0);
    Ok(json!({
        "generatedAt": crate::server_local_servers::iso_now(),
        "timezone": {"utcOffsetMinutes": offset.trunc() as i64, "today": today},
        "identity": {
            "homeDirBasename": base,
            "initials": initials,
            "defaultHandle": sanitize_handle(&base),
        },
        "activity": {
            "currentStreakDays": current,
            "longestStreakDays": longest,
            "totalPromptsSent": total_prompts,
            "totalThreads": total_threads,
            "promptsToday": prompts_today,
            "heatmapMetric": "prompts",
            "heatmap": heatmap,
        },
        "activeHours": active_hours,
        "insights": {
            "topProvider": top_provider.map_or(Value::Null, Value::String),
            "topProviderPercent": top_provider_percent.map_or(Value::Null, |value| json!(value)),
            "topReasoning": top_reasoning.map_or(Value::Null, Value::String),
            "topReasoningPercent": top_reasoning_percent.map_or(Value::Null, |value| json!(value)),
            "skillsExplored": skills_explored,
            "totalSkillsUsed": total_skills_used,
        },
        "providerModels": provider_models,
        "skills": skills,
        "mostUsedSkill": most_used_skill,
        "mostWorkedProject": best_project,
        "quota": {
            "status": "unavailable",
            "provider": Value::Null,
            "window": Value::Null,
            "usedPercent": Value::Null,
            "resetsAt": Value::Null,
            "planName": Value::Null,
        },
    }))
}

// ── stats.getProfileTokenStats ──────────────────────────────────────────────

fn get_profile_token_stats(payload: &Value) -> Result<Value, WsErr> {
    let offset = n(member(payload, "utcOffsetMinutes"));
    let Some(state) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    let conn = &state.conn;
    let turn_sel = turn_selections(conn);
    let selections = thread_model_selections(conn);

    // Live deltas (ported fn keeps user-origin rows only) + Claude accounting.
    let mut deltas: Vec<Value> = Vec::new();
    for (thread, fb, rows) in token_activity_rows(conn, &turn_sel, &selections, None) {
        let _ = thread;
        if let Ok(rows) =
            profilestatsarchive_rs::port::aggregate_thread_token_rows(Value::Array(rows), fb)
        {
            deltas.extend(rows);
        }
    }
    let lineage = thread_lineage(conn);
    let session_instances = thread_session_instances(conn);
    let claude = claude_completion_accounting(conn, &turn_sel, &selections, &lineage);
    for row in &claude.completed_rows {
        if row.provider != "claudeAgent" || !row.turn_id_present {
            continue;
        }
        let key = format!("{}\u{0}{}", row.thread, row.turn);
        if !claude
            .claude_token_winner
            .get(&key)
            .is_some_and(|(_, winner)| winner == &row.activity_id)
        {
            continue;
        }
        for token_row in claude_token_rows_for(
            row,
            &key,
            &claude.accounting.resumed_first_turns,
            &claude.accounting.cache_reads,
            &claude.legacy_usage,
            &session_instances,
        ) {
            // Profile totals count user-dispatched work only.
            if token_row
                .dispatch_origin
                .as_deref()
                .is_some_and(|origin| origin != "user")
            {
                continue;
            }
            deltas.push(json!({
                "createdAt": token_row.created_at,
                "provider": token_row.provider,
                "instanceId": token_row.instance_id,
                "model": token_row.model,
                "tokens": token_row.tokens,
            }));
        }
    }
    // Deleted tombstones keep lifetime totals after purges. Like upstream,
    // Claude rows are trusted only when the snapshot recorded version 1.
    deltas.extend(query_rows(
        conn,
        "SELECT created_at AS createdAt, COALESCE(provider, 'unknown') AS provider, \
         COALESCE(provider_instance_id, provider, 'unknown') AS instanceId, \
         COALESCE(model, 'unknown') AS model, tokens \
         FROM profile_stats_deleted_tokens \
         WHERE COALESCE(provider, 'unknown') != 'claudeAgent' \
            OR token_accounting_version = 1",
    ));

    let mut lifetime = 0.0;
    let mut by_day: HashMap<String, (f64, i64)> = HashMap::new();
    let mut by_model: Vec<(String, String, String, f64)> = Vec::new();
    let mut provider_tokens: Vec<(String, f64)> = Vec::new();
    for row in &deltas {
        let tokens = n(member(row, "tokens")).max(0.0);
        if tokens <= 0.0 {
            continue;
        }
        let ms = date_parse_ms(member(row, "createdAt"));
        if !ms.is_finite() {
            continue;
        }
        lifetime += tokens;
        let (day, weekday) = local_day(ms, offset);
        by_day.entry(day).or_insert((0.0, weekday)).0 += tokens;
        let provider = profilestats_rs::port::normalize_provider_kind(
            member(row, "provider").clone(),
            Some(member(row, "model").clone()),
        )
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into());
        let instance_value = str_field(row, "instanceId");
        let instance = normalize_provider_instance_id(instance_value.as_deref());
        let model = normalized_model(str_field(row, "model"));
        match by_model
            .iter_mut()
            .find(|m| m.0 == provider && m.1 == instance && m.2 == model)
        {
            Some(m) => m.3 += tokens,
            None => by_model.push((provider.clone(), instance, model, tokens)),
        }
        if provider != "unknown" {
            match provider_tokens.iter_mut().find(|p| p.0 == provider) {
                Some(p) => p.1 += tokens,
                None => provider_tokens.push((provider, tokens)),
            }
        }
    }

    // Providers with turns but no token telemetry are "unavailable".
    let mut turn_providers: HashSet<String> = HashSet::new();
    for row in turn_insight_rows(conn).into_iter().chain(deleted_turn_rows(conn)) {
        let p = profilestats_rs::port::normalize_provider_kind(
            member(&row, "provider").clone(),
            Some(member(&row, "model").clone()),
        )
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".into());
        if p != "unknown" {
            turn_providers.insert(p);
        }
    }
    let token_providers: HashSet<String> = provider_tokens.iter().map(|p| p.0.clone()).collect();
    let mut unavailable: Vec<String> = turn_providers
        .difference(&token_providers)
        .cloned()
        .collect();
    unavailable.sort();

    let total_provider_tokens: f64 = provider_tokens.iter().map(|p| p.1).sum();
    provider_tokens.sort_by(|a, b| b.1.total_cmp(&a.1));
    by_model.sort_by(|a, b| {
        b.3.total_cmp(&a.3)
            .then_with(|| compare_text(&a.0, &b.0))
            .then_with(|| compare_text(&a.1, &b.1))
            .then_with(|| compare_text(&a.2, &b.2))
    });
    by_model.truncate(8);
    let mut days: Vec<(String, i64, f64)> = by_day
        .iter()
        .map(|(d, (c, w))| (d.clone(), *w, *c))
        .collect();
    days.sort_by(|a, b| a.0.cmp(&b.0));
    let today_key = local_day(now_ms(), offset).0;
    let heatmap = build_heatmap(&by_day, &today_key);
    let mut peak: Option<&(String, i64, f64)> = None;
    for day in &days {
        if peak.is_none_or(|current| day.2 > current.2) {
            peak = Some(day);
        }
    }

    let available = lifetime > 0.0;
    Ok(json!({
        "available": available,
        "lifetimeTotalTokens": if available { json!(lifetime) } else { Value::Null },
        "peakDayTokens": peak.map(|p| json!(p.2)).unwrap_or(Value::Null),
        "peakDay": peak.map(|p| json!(p.0)).unwrap_or(Value::Null),
        "providers": provider_tokens.iter().map(|p| json!(p.0)).collect::<Vec<_>>(),
        "unavailableProviders": unavailable,
        "topProvider": provider_tokens.first().map(|p| json!(p.0)).unwrap_or(Value::Null),
        "topProviderPercent": match provider_tokens.first() {
            Some(top) if total_provider_tokens > 0.0 => {
                json!(percent1(top.1, total_provider_tokens))
            }
            _ => Value::Null,
        },
        "models": by_model.iter().map(|(p, i, m, t)| json!({
            "provider": p,
            "instanceId": i,
            "model": m,
            "tokens": t,
            "percent": percent1(*t, lifetime),
        })).collect::<Vec<_>>(),
        "heatmapMetric": "tokens",
        "heatmap": heatmap,
    }))
}

// ── stats.getRecap ──────────────────────────────────────────────────────────

fn get_recap(payload: &Value) -> Result<Value, WsErr> {
    let ranges = recapstats_rs::port::resolve_recap_ranges(payload.clone()).map_err(err)?;
    if let Some(e) = s(member(&ranges, "error")) {
        return Err(err(e));
    }
    let window = member(&ranges, "window").clone();
    let from = s(member(&window, "from")).unwrap_or("").to_string();
    let to = s(member(&window, "to")).unwrap_or("").to_string();
    let Some(state) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    let conn = &state.conn;

    let prompt_rows = prompt_rows(conn, Some(&from), Some(&to));

    // Turn rows: requested in the window, model/provider via turn selection.
    let turn_sel = turn_selections(conn);
    let selections = thread_model_selections(conn);
    let mut turn_rows: Vec<Value> = Vec::new();
    for row in query_rows(
        conn,
        &format!(
            "SELECT thread_id AS threadId, turn_id AS turnId, state, requested_at AS requestedAt, \
             started_at AS startedAt, completed_at AS completedAt \
             FROM projection_turns WHERE requested_at >= '{from}' AND requested_at < '{to}'"
        ),
    ) {
        let key = format!(
            "{}\u{0}{}",
            s(member(&row, "threadId")).unwrap_or(""),
            s(member(&row, "turnId")).unwrap_or("")
        );
        let ms = turn_sel.get(&key).cloned().unwrap_or(Value::Null);
        let fb = selections
            .get(s(member(&row, "threadId")).unwrap_or(""))
            .cloned()
            .unwrap_or(Value::Null);
        turn_rows.push(json!({
            "requestedAt": member(&row, "requestedAt"),
            "startedAt": member(&row, "startedAt"),
            "completedAt": member(&row, "completedAt"),
            "state": member(&row, "state"),
            "provider": if member(&ms, "provider").is_null() { member(&fb, "provider").clone() } else { member(&ms, "provider").clone() },
            "model": if member(&ms, "model").is_null() { member(&fb, "model").clone() } else { member(&ms, "model").clone() },
        }));
    }

    // Token rows: all-origins deltas + Claude usage + deleted analytics rows,
    // each emitted once per covering bucket (0 = window, 1.. = slots).
    let range_list: Vec<Value> = {
        let mut v = vec![window.clone()];
        if let Value::Array(slots) = member(&ranges, "slots") {
            v.extend(slots.iter().cloned());
        }
        v
    };
    let range_ms: Vec<(f64, f64)> = range_list
        .iter()
        .map(|r| (n(member(r, "fromMs")), n(member(r, "toMs"))))
        .collect();
    let (thread_project, projects) = thread_projects(conn);
    let project_of = |thread: &str| -> (Value, Value) {
        let pid = thread_project.get(thread).cloned().map(Value::String);
        match &pid {
            Some(Value::String(id)) => {
                let title = projects
                    .get(id)
                    .map(|p| member(p, "title").clone())
                    .unwrap_or(Value::Null);
                (Value::String(id.clone()), title)
            }
            _ => (Value::Null, Value::Null),
        }
    };
    let mut token_rows: Vec<Value> = Vec::new();
    let emit_token = |token_rows: &mut Vec<Value>, d: &DeltaRow, pid: &Value, title: &Value| {
        let ms = date_parse_ms(&d.created_at);
        if !ms.is_finite() {
            return;
        }
        for (bucket, (rf, rt)) in range_ms.iter().enumerate() {
            if ms >= *rf && ms < *rt {
                token_rows.push(json!({
                    "bucket": bucket,
                    "tokens": d.tokens,
                    "cacheTokens": d.cache_tokens,
                    "origin": origin_str(&d.origin),
                    "provider": d.provider.clone().map(Value::String).unwrap_or(Value::Null),
                    "model": d.model.clone().map(Value::String).unwrap_or(Value::Null),
                    "projectId": pid,
                    "title": title,
                }));
            }
        }
    };
    for (thread, fb, rows) in token_activity_rows(conn, &turn_sel, &selections, None) {
        let (pid, title) = project_of(&thread);
        for d in token_deltas(&rows, &fb) {
            emit_token(&mut token_rows, &d, &pid, &title);
        }
    }
    for row in query_rows(
        conn,
        "SELECT thread_id AS threadId, turn_id AS turnId, created_at AS createdAt, payload_json \
         FROM projection_thread_activities WHERE kind = 'turn.completed' \
         ORDER BY thread_id, sequence, created_at, activity_id",
    ) {
        let Some(thread) = s(member(&row, "threadId")).map(str::to_string) else {
            continue;
        };
        let (pid, title) = project_of(&thread);
        let payload: Value = s(member(&row, "payload_json"))
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or(Value::Null);
        let Some(usage) = member(&payload, "modelUsage").as_object() else {
            continue;
        };
        let key = format!("{}\u{0}{}", thread, s(member(&row, "turnId")).unwrap_or(""));
        let ms_sel = turn_sel.get(&key).cloned().unwrap_or(Value::Null);
        let provider = s(member(&payload, "provider"))
            .map(str::to_string)
            .or_else(|| str_field(&ms_sel, "provider"))
            .unwrap_or_else(|| "claudeAgent".to_string());
        for (model, u) in usage {
            let num = |k: &str| finite_counter(u, k).unwrap_or(0.0);
            let input = num("inputTokens");
            let output = num("outputTokens");
            let cache_read = num("cacheReadInputTokens");
            let cache_write = num("cacheCreationInputTokens");
            let total = num("totalTokens");
            let tokens = if total > 0.0 {
                total
            } else {
                input + output + cache_read + cache_write
            };
            if tokens <= 0.0 {
                continue;
            }
            let d = DeltaRow {
                turn: None,
                prompt_tokens: None,
                created_at: member(&row, "createdAt").clone(),
                provider: Some(provider.clone()),
                instance_id: str_field(&ms_sel, "instanceId"),
                model: Some(model.clone()),
                origin: str_field(&ms_sel, "dispatchOrigin").unwrap_or_else(|| "user".into()),
                tokens,
                cache_tokens: cache_read,
                split: Some((tokens, cache_read, cache_write, output)),
            };
            emit_token(&mut token_rows, &d, &pid, &title);
        }
    }
    // Deleted analytics tokens are pre-aggregated deltas with their own origin.
    for row in query_rows(
        conn,
        &format!(
            "SELECT created_at AS createdAt, tokens, dispatch_origin AS dispatchOrigin, provider, \
             model, project_id AS projectId FROM usage_analytics_deleted_tokens \
             WHERE created_at >= '{from}' AND created_at < '{to}'"
        ),
    ) {
        let d = DeltaRow {
            turn: None,
            prompt_tokens: None,
            created_at: member(&row, "createdAt").clone(),
            provider: str_field(&row, "provider"),
            instance_id: None,
            model: str_field(&row, "model"),
            origin: str_field(&row, "dispatchOrigin").unwrap_or_else(|| "user".into()),
            tokens: n(member(&row, "tokens")).max(0.0),
            cache_tokens: 0.0,
            split: None,
        };
        let pid = member(&row, "projectId").clone();
        let title = s(&pid)
            .and_then(|id| projects.get(id))
            .map(|p| member(p, "title").clone())
            .unwrap_or(Value::Null);
        emit_token(&mut token_rows, &d, &pid, &title);
    }

    recapstats_rs::port::build_recap(json!({
        "ranges": ranges,
        "promptRows": prompt_rows,
        "tokenRows": token_rows,
        "turnRows": turn_rows,
        "nowMs": now_ms(),
    }))
    .map_err(err)
    .map(|mut out| {
        out["generatedAt"] = json!(crate::server_local_servers::iso_now());
        out
    })
}

// ── stats.getUsageAnalytics ─────────────────────────────────────────────────

fn get_usage_analytics(payload: &Value) -> Result<Value, WsErr> {
    let window = usageanalyticsstats_rs::port::resolve_usage_analytics_window(payload.clone())
        .map_err(err)?;
    if let Some(e) = s(member(&window, "error")) {
        return Err(err(e));
    }
    let from = s(member(&window, "from")).unwrap_or("").to_string();
    let to = s(member(&window, "to")).unwrap_or("").to_string();
    let scope = s(member(payload, "scope")).unwrap_or("synara").to_string();
    let Some(state) = open_state_copy() else {
        return Err(err("state.sqlite is unavailable"));
    };
    let conn = &state.conn;
    let turn_sel = turn_selections(conn);
    let selections = thread_model_selections(conn);
    let (thread_project, projects) = thread_projects(conn);
    let thread_lineage = thread_lineage(conn);
    let project_of = |thread: &str| -> (Value, Value) {
        let pid = thread_project.get(thread).cloned().map(Value::String);
        match &pid {
            Some(Value::String(id)) => {
                let title = projects
                    .get(id)
                    .map(|p| member(p, "title").clone())
                    .unwrap_or(Value::Null);
                (Value::String(id.clone()), title)
            }
            _ => (Value::Null, Value::Null),
        }
    };

    let from_ms = date_parse_ms(&Value::String(from.clone()));
    let to_ms = date_parse_ms(&Value::String(to.clone()));
    let in_window = |ms: f64| ms.is_finite() && ms >= from_ms && ms < to_ms;
    // Token rows: quarter-hour buckets over all-origins deltas + Claude usage.
    let agy_ids = sessions::conversation_ids(conn);
    let mut covered = HashSet::new();
    let mut token_rows: Vec<Value> = Vec::new();
    for (thread, fb, rows) in token_activity_rows(conn, &turn_sel, &selections, None) {
        let (pid, title) = project_of(&thread);
        for d in token_deltas(&rows, &fb) {
            let ms = date_parse_ms(&d.created_at);
            if !in_window(ms) {
                continue;
            }
            token_rows.push(json!({
                "hour": hour_bucket(ms),
                "conversationId": agy_ids.get(&thread).filter(|_| d.provider.as_deref() == Some("antigravity")),
                "threadId": thread,
                "turnId": d.turn,
                "promptTokens": d.prompt_tokens,
                "provider": d.provider.clone().map(Value::String).unwrap_or(Value::Null),
                "model": d.model.clone().map(Value::String).unwrap_or(Value::Null),
                "projectId": pid,
                "title": title,
                "origin": origin_str(&d.origin),
                "tokens": d.tokens,
                "cacheTokens": d.cache_tokens,
                "splitTokens": d.split.map(|s| s.0).unwrap_or(0.0),
                "splitCacheTokens": d.split.map(|s| s.1).unwrap_or(0.0),
                "cacheWriteTokens": d.split.map(|s| s.2).unwrap_or(0.0),
                "outputTokens": d.split.map(|s| s.3).unwrap_or(0.0),
            }));
        }
    }
    let mut cost_rows: Vec<Value> = Vec::new();
    let mut latest_cumulative_cost: HashMap<(String, String), f64> = HashMap::new();
    let session_instances = thread_session_instances(conn);
    let ClaudeCompletionAccounting {
        completed_rows,
        accounting,
        claude_winner,
        claude_token_winner,
        legacy_usage,
    } = claude_completion_accounting(conn, &turn_sel, &selections, &thread_lineage);
    let request_cache_reads = accounting.cache_reads;
    let resumed_first_turns = accounting.resumed_first_turns;
    for row in completed_rows {
        let key = format!("{}\u{0}{}", row.thread, row.turn);
        let is_claude = row.provider == "claudeAgent";
        let emit_cost_row = !is_claude
            || claude_winner
                .get(&key)
                .is_some_and(|(_, winner)| winner == &row.activity_id);
        let emit_token_row = !is_claude
            || claude_token_winner
                .get(&key)
                .is_some_and(|(_, winner)| winner == &row.activity_id);
        if !emit_cost_row && !emit_token_row {
            continue;
        }
        let claude_tokens = if is_claude && emit_token_row {
            claude_token_rows_for(
                &row,
                &key,
                &resumed_first_turns,
                &request_cache_reads,
                &legacy_usage,
                &session_instances,
            )
        } else {
            Vec::new()
        };
        let ClaudeCompletedRow {
            thread,
            turn,
            turn_id_present,
            created_at,
            payload,
            ms,
            fb,
            provider,
            ..
        } = row;
        let (pid, title) = project_of(&thread);
        let version_one = token_accounting_version_is_one(&payload);
        if emit_cost_row {
            let payload_provider = match member(&payload, "provider") {
                Value::Null => None,
                Value::String(provider) => Some(provider.clone()),
                _ => Some(String::new()),
            };
            let provider_column = str_field(&ms, "provider")
                .or_else(|| str_field(&fb, "provider"))
                .unwrap_or_else(|| "unknown".into());
            let payload_provider_key = payload_provider.clone().unwrap_or_default();
            // `totalCostUsd` is one turn's cost; `cumulativeCostUsd` (ACP, Cursor)
            // is a running session total, so each turn costs its increase over the
            // same provider's previous total in the thread.
            let cumulative_cost = member(&payload, "cumulativeCostUsd")
                .as_f64()
                .filter(|value| value.is_finite());
            let is_cumulative = cumulative_cost.is_some();
            let cost = if let Some(cumulative) = cumulative_cost {
                let cost_key = (thread.clone(), payload_provider_key);
                let delta = match latest_cumulative_cost.get(&cost_key) {
                    Some(previous) if cumulative >= *previous => cumulative - *previous,
                    _ => cumulative,
                };
                latest_cumulative_cost.insert(cost_key, cumulative);
                Some(delta)
            } else {
                member(&payload, "totalCostUsd")
                    .as_f64()
                    .filter(|value| value.is_finite())
            };
            // Before per-turn accounting (tokenAccountingVersion 1), Claude stored
            // the SDK's running process total as each turn's cost; summing those
            // would count earlier turns again. Cumulative rows carry no accounting
            // version in the upstream cost projection, so they never pass for Claude.
            let cost_provider = if is_cumulative {
                provider_column.as_str()
            } else {
                payload_provider
                    .as_deref()
                    .unwrap_or(provider_column.as_str())
            };
            let claude_cost_excluded =
                cost_provider == "claudeAgent"
                    && (is_cumulative || !version_one || resumed_first_turns.contains(&key));
            if !claude_cost_excluded {
                if turn_id_present && cost.is_some_and(|value| value >= 0.) {
                    covered.insert((thread.clone(), turn.clone(), provider.clone()));
                }
                if let Some(cost) = cost.filter(|cost| *cost > 0.0) {
                    let hour_ms = date_parse_ms(&created_at);
                    if in_window(hour_ms) {
                        cost_rows.push(json!({
                            "hour": hour_bucket(hour_ms),
                            "provider": provider,
                            "model": str_field(&ms, "model")
                                .or_else(|| str_field(&fb, "model"))
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                            "projectId": pid,
                            "title": title,
                            "costUsd": cost,
                            "turns": 1,
                        }));
                    }
                }
            }
        }
        if !emit_token_row {
            continue;
        }
        // Claude token rows: shared versioned modelUsage accounting, with
        // retained per-turn main-loop usage as the fallback.
        if is_claude {
            let hour_ms = date_parse_ms(&created_at);
            if in_window(hour_ms) {
                let hour = hour_bucket(hour_ms);
                for token_row in &claude_tokens {
                    let origin =
                        origin_str(token_row.dispatch_origin.as_deref().unwrap_or_default());
                    token_rows.push(json!({
                        "hour": hour,
                        "provider": "claudeAgent",
                        "threadId": thread,
                        "turnId": turn,
                        "model": token_row.model.as_str(),
                        "projectId": pid,
                        "title": title,
                        "origin": origin,
                        "tokens": token_row.tokens,
                        "cacheTokens": token_row.cache_tokens,
                        "splitTokens": 0,
                        "splitCacheTokens": 0,
                        "cacheWriteTokens": 0,
                        "outputTokens": 0,
                    }));
                }
            }
        } else if let Some(usage) = member(&payload, "modelUsage").as_object() {
            let hour_ms = date_parse_ms(&created_at);
            if in_window(hour_ms) {
                for (model, u) in usage {
                    let num = |k: &str| finite_counter(u, k).unwrap_or(0.0);
                    let input = num("inputTokens");
                    let output = num("outputTokens");
                    let cache_read = num("cacheReadInputTokens");
                    let cache_write = num("cacheCreationInputTokens");
                    let total = num("totalTokens");
                    let tokens = if total > 0.0 {
                        total
                    } else {
                        input + output + cache_read + cache_write
                    };
                    if tokens <= 0.0 {
                        continue;
                    }
                    token_rows.push(json!({
                        "hour": hour_bucket(hour_ms),
                        "threadId": thread,
                        "turnId": turn,
                        "conversationId": agy_ids.get(&thread).filter(|_| provider == "antigravity"),
                        "promptTokens": input + cache_read + cache_write,
                        "provider": s(member(&payload, "provider"))
                            .map(str::to_string)
                            .or_else(|| str_field(&ms, "provider"))
                            .unwrap_or_else(|| "claudeAgent".into()),
                        "model": model,
                        "projectId": pid,
                        "title": title,
                        "origin": origin_str(&str_field(&ms, "dispatchOrigin").unwrap_or_default()),
                        "tokens": tokens,
                        "cacheTokens": cache_read,
                        "splitTokens": tokens,
                        "splitCacheTokens": cache_read,
                        "cacheWriteTokens": cache_write,
                        "outputTokens": output,
                    }));
                }
            }
        }
    }
    // Deleted analytics tokens.
    for row in query_rows(
        conn,
        &format!(
            "SELECT created_at AS createdAt, tokens, dispatch_origin AS dispatchOrigin, provider, \
             model, antigravity_session_digest AS digest, project_id AS projectId FROM usage_analytics_deleted_tokens \
             WHERE created_at >= '{from}' AND created_at < '{to}'"
        ),
    ) {
        let ms = date_parse_ms(member(&row, "createdAt"));
        if !ms.is_finite() {
            continue;
        }
        let pid = member(&row, "projectId").clone();
        let title = s(&pid)
            .and_then(|id| projects.get(id))
            .map(|p| member(p, "title").clone())
            .unwrap_or(Value::Null);
        token_rows.push(json!({
            "hour": hour_bucket(ms),
            "archived": true,
            "archivedAntigravityDigest": row["digest"],
            "provider": member(&row, "provider"),
            "model": member(&row, "model"),
            "projectId": pid,
            "title": title,
            "origin": origin_str(&str_field(&row, "dispatchOrigin").unwrap_or_default()),
            "tokens": n(member(&row, "tokens")).max(0.0),
            "cacheTokens": 0,
            "splitTokens": 0,
            "splitCacheTokens": 0,
            "cacheWriteTokens": 0,
            "outputTokens": 0,
        }));
    }
    // Pre-Claude-accounting archive: only versioned Claude rows are trusted.
    for row in query_rows(
        conn,
        &format!(
            "SELECT d.created_at AS createdAt, COALESCE(d.provider, 'unknown') AS provider, \
             COALESCE(d.model, 'unknown') AS model, d.tokens AS tokens, \
             d.antigravity_session_digest AS digest, dt.project_id AS projectId \
             FROM profile_stats_deleted_tokens d \
             LEFT JOIN profile_stats_deleted_threads dt ON dt.thread_id = d.thread_id \
             WHERE d.created_at >= '{from}' AND d.created_at < '{to}' \
               AND (COALESCE(d.provider, 'unknown') != 'claudeAgent' \
                 OR d.token_accounting_version = 1)"
        ),
    ) {
        let ms = date_parse_ms(member(&row, "createdAt"));
        if !ms.is_finite() {
            continue;
        }
        let pid = member(&row, "projectId").clone();
        let title = s(&pid)
            .and_then(|id| projects.get(id))
            .map(|p| member(p, "title").clone())
            .unwrap_or(Value::Null);
        token_rows.push(json!({
            "hour": hour_bucket(ms),
            "archived": true,
            "archivedAntigravityDigest": row["digest"],
            "provider": member(&row, "provider"),
            "model": member(&row, "model"),
            "projectId": pid,
            "title": title,
            "origin": "user",
            "tokens": n(member(&row, "tokens")).max(0.0),
            "cacheTokens": 0,
            "splitTokens": 0,
            "splitCacheTokens": 0,
            "cacheWriteTokens": 0,
            "outputTokens": 0,
        }));
    }

    // Turn rows: requested in the window, grouped by quarter hour.
    let mut turn_groups: HashMap<String, Value> = HashMap::new();
    for row in query_rows(
        conn,
        &format!(
            "SELECT thread_id AS threadId, turn_id AS turnId, state, requested_at AS requestedAt, \
             completed_at AS completedAt FROM projection_turns \
             WHERE requested_at >= '{from}' AND requested_at < '{to}'"
        ),
    ) {
        let ms_req = date_parse_ms(member(&row, "requestedAt"));
        if !ms_req.is_finite() {
            continue;
        }
        let thread = s(member(&row, "threadId")).unwrap_or("");
        let key = format!("{}\u{0}{}", thread, s(member(&row, "turnId")).unwrap_or(""));
        let ms = turn_sel.get(&key).cloned().unwrap_or(Value::Null);
        let fb = selections.get(thread).cloned().unwrap_or(Value::Null);
        let provider = s(member(&ms, "provider"))
            .or_else(|| s(member(&fb, "provider")))
            .unwrap_or("unknown");
        let model = s(member(&ms, "model"))
            .or_else(|| s(member(&fb, "model")))
            .unwrap_or("unknown");
        let (pid, title) = project_of(thread);
        let gkey = format!(
            "{}\u{0}{provider}\u{0}{model}\u{0}{pid}",
            hour_bucket(ms_req)
        );
        let entry = turn_groups.entry(gkey).or_insert_with(|| {
            json!({
                "hour": hour_bucket(ms_req),
                "provider": provider,
                "model": model,
                "projectId": pid,
                "title": title,
                "turns": 0,
                "completedTurns": 0,
                "failedTurns": 0,
            })
        });
        entry["turns"] = json!(n(member(entry, "turns")) + 1.0);
        if !member(&row, "completedAt").is_null() {
            entry["completedTurns"] = json!(n(member(entry, "completedTurns")) + 1.0);
        }
        if matches!(s(member(&row, "state")), Some("failed" | "error")) {
            entry["failedTurns"] = json!(n(member(entry, "failedTurns")) + 1.0);
        }
    }
    let turn_rows: Vec<Value> = turn_groups.into_values().collect();

    let device = scope == "mac";
    let mut reported = HashSet::new();
    for row in &mut token_rows {
        let key = (str_field(row, "threadId"), str_field(row, "turnId"), str_field(row, "provider"));
        let paid = match key {
            (Some(t), Some(id), Some(p)) => covered.contains(&(t, id, p)),
            _ => false,
        };
        row["reported"] = json!(paid);
        if paid && let Some(id) = row["conversationId"].as_str() {
            reported.insert(id.to_owned());
        }
    }
    let roots = if device { sessions::roots(conn) } else { Vec::new() };
    drop(state);
    let mut files = sessions::conversations(device, from_ms as i64, to_ms as i64, &mut token_rows, &reported);
    if device {
        files.extend(sessions::scan(from_ms as i64));
    }
    let needs_prices = token_rows.iter().any(|row| {
        n(&row["splitTokens"]) > 0. && row["reported"] != true
    }) || files
        .iter()
        .flatten()
        .any(|r| r["kind"] == "usage" && r["reportedCostUsd"].is_null());
    let prices = pricing::load(needs_prices);
    let session_rows = if files.is_empty() {
        Value::Null
    } else {
        let mut rows = sessions::summarize(files, &window, &prices, &roots).map_err(err)?;
        rows["listedProviders"] = if device { rows["providers"].clone() } else { json!([]) };
        // Only Claude and Codex transcripts replace a whole provider.
        if let Some(providers) = rows["providers"].as_array_mut() {
            providers.retain(|provider| provider != "antigravity");
        }
        rows
    };

    usageanalyticsstats_rs::port::build_usage_analytics(json!({
        "window": {"from": from, "to": to},
        "tokenRows": token_rows,
        "turnRows": turn_rows,
        "costRows": cost_rows,
        "sessionFiles": session_rows,
        "prices": prices,
        "scope": scope,
        "nowMs": now_ms(),
    }))
    .map_err(err)
}

fn thread_project_info(conn: &rusqlite::Connection, thread: &str) -> (Value, Value) {
    let pid: Option<String> = conn
        .query_row(
            "SELECT project_id FROM projection_threads WHERE thread_id = ?1",
            [thread],
            |r| r.get(0),
        )
        .ok();
    match pid {
        Some(id) => {
            let title: Option<String> = conn
                .query_row(
                    "SELECT title FROM projection_projects WHERE project_id = ?1",
                    [&id],
                    |r| r.get(0),
                )
                .ok();
            (
                Value::String(id),
                title.map(Value::String).unwrap_or(Value::Null),
            )
        }
        None => (Value::Null, Value::Null),
    }
}

/// `stats.getThreadCosts` — per-task cost telemetry: each thread's cost in USD
/// and token totals, attributed by provider/harness and model. Threads are
/// tasks in Synara (kanban cards are threads), so this is the per-task view
/// the aggregate analytics cannot answer.
fn get_thread_costs(payload: &Value) -> Result<Value, WsErr> {
    let conn =
        crate::orchestration_engine::open_state_rw().map_err(|_| err("Failed to open state."))?;
    let project_filter = payload["projectId"].as_str().map(str::to_string);
    let limit = payload["limit"].as_i64().unwrap_or(200).clamp(1, 1000);
    let mut sql =
        "SELECT a.thread_id, a.turn_id, a.payload_json FROM projection_thread_activities a \
         WHERE a.kind = 'turn.completed' ORDER BY a.sequence"
            .to_string();
    let rows = query_rows(&conn, &sql);
    sql.clear();
    struct Agg {
        cost: f64,
        input: f64,
        output: f64,
        cache_read: f64,
        cache_write: f64,
        turns: i64,
        providers: std::collections::HashSet<String>,
        models: std::collections::HashSet<String>,
        last_at: String,
    }
    let mut by_thread: std::collections::HashMap<String, Agg> = std::collections::HashMap::new();
    let mut latest_cumulative_cost: HashMap<(String, String), f64> = HashMap::new();
    for row in rows {
        let Some(thread) = s(member(&row, "thread_id")).map(str::to_string) else {
            continue;
        };
        if let Some(pid) = &project_filter {
            let (tpid, _) = thread_project_info(&conn, &thread);
            if tpid.as_str() != Some(pid.as_str()) {
                continue;
            }
        }
        let Some(p) =
            s(member(&row, "payload_json")).and_then(|t| serde_json::from_str::<Value>(t).ok())
        else {
            continue;
        };
        let payload_provider = s(member(&p, "provider")).unwrap_or("").to_string();
        let cost = if let Some(cumulative) = member(&p, "cumulativeCostUsd")
            .as_f64()
            .filter(|value| value.is_finite())
        {
            let cost_key = (thread.clone(), payload_provider);
            let delta = match latest_cumulative_cost.get(&cost_key) {
                Some(previous) if cumulative >= *previous => cumulative - *previous,
                _ => cumulative,
            };
            latest_cumulative_cost.insert(cost_key, cumulative);
            Some(delta)
        } else {
            member(&p, "totalCostUsd").as_f64()
        };
        let agg = by_thread.entry(thread.clone()).or_insert_with(|| Agg {
            cost: 0.0,
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            turns: 0,
            providers: std::collections::HashSet::new(),
            models: std::collections::HashSet::new(),
            last_at: String::new(),
        });
        agg.turns += 1;
        if let Some(provider) = s(member(&p, "provider")) {
            agg.providers.insert(provider.to_string());
        }
        if let Some(cost) = cost {
            agg.cost += cost;
        }
        if let Some(usage) = member(&p, "modelUsage").as_object() {
            for (model, u) in usage {
                agg.models.insert(model.clone());
                agg.input += finite_counter(u, "inputTokens").unwrap_or(0.0);
                agg.output += finite_counter(u, "outputTokens").unwrap_or(0.0);
                agg.cache_read += finite_counter(u, "cacheReadInputTokens").unwrap_or(0.0);
                agg.cache_write += finite_counter(u, "cacheCreationInputTokens").unwrap_or(0.0);
            }
        }
    }
    let mut out: Vec<Value> = by_thread
        .into_iter()
        .map(|(thread, agg)| {
            let (pid, title) = thread_project_info(&conn, &thread);
            json!({
                "threadId": thread,
                "projectId": pid,
                "title": title,
                "costUsd": agg.cost,
                "inputTokens": agg.input,
                "outputTokens": agg.output,
                "cacheReadTokens": agg.cache_read,
                "cacheWriteTokens": agg.cache_write,
                "turns": agg.turns,
                "providers": agg.providers.into_iter().collect::<Vec<_>>(),
                "models": agg.models.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b["costUsd"]
            .as_f64()
            .unwrap_or(0.0)
            .partial_cmp(&a["costUsd"].as_f64().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(limit as usize);
    Ok(json!({ "threads": out }))
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "stats.getProfileStats" => get_profile_stats(payload),
        "stats.getProfileTokenStats" => get_profile_token_stats(payload),
        "stats.getRecap" => get_recap(payload),
        "stats.getUsageAnalytics" => get_usage_analytics(payload),
        "stats.getThreadCosts" => get_thread_costs(payload),
        _ => Err(err("unknown stats tag")),
    }
}

/// Port of `deriveInitials` (apps/server/src/profileStats.ts): first letters of
/// the first two words split on whitespace, '.', '_' and '-'; a single word
/// gives its first two letters; empty gives "SY".
fn derive_initials(name: &str) -> String {
    let parts: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
        .filter(|p| !p.is_empty())
        .collect();
    let out: String = if parts.len() >= 2 {
        parts[..2].iter().filter_map(|p| p.chars().next()).collect()
    } else {
        parts
            .first()
            .copied()
            .unwrap_or(name)
            .chars()
            .take(2)
            .collect()
    };
    if out.is_empty() {
        "SY".to_string()
    } else {
        out.to_uppercase()
    }
}

/// Port of `sanitizeHandle` (apps/server/src/profileStats.ts): lowercase, keep
/// only [a-z0-9_], fall back to "synara".
fn sanitize_handle(basename: &str) -> String {
    let slug: String = basename
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .collect();
    format!("@{}", if slug.is_empty() { "synara" } else { &slug })
}

#[cfg(test)]
mod usage_analytics_tests {
    use super::{
        HEATMAP_WINDOW_DAYS, add_days_iso, build_heatmap, get_profile_stats,
        get_profile_token_stats, get_usage_analytics, local_day, now_ms,
        snapshot_thread_profile_stats, weekday_of,
    };
    use rusqlite::params;
    use serde_json::{Value, json};

    struct HomeGuard {
        previous: Option<String>,
        dir: std::path::PathBuf,
    }

    impl HomeGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "{prefix}-{}",
                crate::orchestration_engine::uuid_v4()
            ));
            std::fs::create_dir_all(dir.join("userdata")).unwrap();
            let previous = std::env::var("SYNARA_HOME").ok();
            unsafe {
                std::env::set_var("SYNARA_HOME", &dir);
            }
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            crate::migrations::run_pending(&conn).unwrap();
            Self { previous, dir }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => unsafe { std::env::set_var("SYNARA_HOME", value) },
                None => unsafe { std::env::remove_var("SYNARA_HOME") },
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn insert_turn_start(
        conn: &rusqlite::Connection,
        sequence: i64,
        thread: &str,
        turn: &str,
        provider: &str,
    ) {
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
             VALUES (?1,'thread',?2,?3,'thread.turn-start-requested',?4,NULL,NULL,NULL,'user',?5,'{}')",
            params![
                format!("start-{sequence}"),
                thread,
                sequence,
                "2026-01-01T00:00:00.000Z",
                json!({
                    "turnId": turn,
                    "dispatchOrigin": "user",
                    "modelSelection": {"provider": provider, "model": "claude-sonnet"},
                })
                .to_string(),
            ],
        )
        .unwrap();
    }

    fn insert_turn_start_payload(
        conn: &rusqlite::Connection,
        sequence: i64,
        stream_id: &str,
        payload: Value,
    ) {
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
             VALUES (?1,'thread',?2,?3,'thread.turn-start-requested',?4,NULL,NULL,NULL,'user',?5,'{}')",
            params![
                format!("start-{sequence}"),
                stream_id,
                sequence,
                "2026-01-01T00:00:00.000Z",
                payload.to_string(),
            ],
        )
        .unwrap();
    }

    fn insert_completed(
        conn: &rusqlite::Connection,
        sequence: i64,
        thread: &str,
        turn: &str,
        created_at: &str,
        payload: Value,
    ) {
        insert_completed_activity(
            conn,
            &format!("completed-{sequence}"),
            sequence,
            thread,
            turn,
            created_at,
            payload,
        );
    }

    fn insert_completed_activity(
        conn: &rusqlite::Connection,
        activity_id: &str,
        sequence: i64,
        thread: &str,
        turn: &str,
        created_at: &str,
        payload: Value,
    ) {
        conn.execute(
            "INSERT INTO projection_thread_activities \
             (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
             VALUES (?1,?2,?3,'info','turn.completed','turn completed',?4,?5,?6)",
            params![
                activity_id,
                thread,
                turn,
                payload.to_string(),
                created_at,
                sequence,
            ],
        )
        .unwrap();
    }

    fn insert_context_window(
        conn: &rusqlite::Connection,
        activity_id: &str,
        sequence: i64,
        thread: &str,
        turn: &str,
        created_at: &str,
        message_id: &str,
        cache_read_tokens: i64,
    ) {
        let payload = json!({
            "claudeCache": {
                "lastRequest": {
                    "messageId": message_id,
                    "cacheReadInputTokens": cache_read_tokens,
                }
            }
        });
        conn.execute(
            "INSERT INTO projection_thread_activities \
             (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
             VALUES (?1,?2,?3,'info','context-window.updated','context window',?4,?5,?6)",
            params![
                activity_id,
                thread,
                turn,
                payload.to_string(),
                created_at,
                sequence,
            ],
        )
        .unwrap();
    }

    fn insert_project_and_thread(
        conn: &rusqlite::Connection,
        thread_id: &str,
        provider: &str,
        model: &str,
    ) {
        conn.execute(
            "INSERT OR IGNORE INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES ('project-1','project','Project','/repo/project','[]','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, created_at, updated_at, model_selection_json) \
             VALUES (?1,'project-1','Thread','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',?2)",
            params![
                thread_id,
                json!({"provider": provider, "model": model}).to_string()
            ],
        )
        .unwrap();
    }

    fn insert_native_child_thread(
        conn: &rusqlite::Connection,
        thread_id: &str,
        parent_thread_id: &str,
        provider: &str,
        model: &str,
    ) {
        conn.execute(
            "INSERT OR IGNORE INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES ('project-1','project','Project','/repo/project','[]','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, created_at, updated_at, model_selection_json, \
              parent_thread_id, creation_source) \
             VALUES (?1,'project-1','Subagent','2026-01-01T00:00:00.000Z',\
                     '2026-01-01T00:00:00.000Z',?2,?3,'provider_native')",
            params![
                thread_id,
                json!({"provider": provider, "model": model}).to_string(),
                parent_thread_id
            ],
        )
        .unwrap();
    }

    fn insert_project_row(
        conn: &rusqlite::Connection,
        project_id: &str,
        kind: &str,
        title: &str,
        workspace_root: &str,
    ) {
        conn.execute(
            "INSERT INTO projection_projects \
             (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            params![project_id, kind, title, workspace_root],
        )
        .unwrap();
    }

    fn insert_thread_in_project(
        conn: &rusqlite::Connection,
        thread_id: &str,
        project_id: &str,
    ) {
        conn.execute(
            "INSERT INTO projection_threads \
             (thread_id, project_id, title, created_at, updated_at, model_selection_json) \
             VALUES (?1, ?2, 'Thread', '2026-01-01T00:00:00.000Z', \
                     '2026-01-01T00:00:00.000Z', ?3)",
            params![
                thread_id,
                project_id,
                json!({"provider": "codex", "model": "gpt-5"}).to_string()
            ],
        )
        .unwrap();
    }

    fn ack_provider_events(conn: &rusqlite::Connection, sequence: i64) {
        conn.execute(
            "INSERT INTO orchestration_consumer_state \
             (consumer_name, last_acked_sequence, created_at, updated_at) \
             VALUES ('provider-command-reactor.v1', ?1, \
                     '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z') \
             ON CONFLICT(consumer_name) DO UPDATE SET last_acked_sequence = excluded.last_acked_sequence",
            params![sequence],
        )
        .unwrap();
    }

    fn ack_all_provider_events(conn: &rusqlite::Connection) {
        let max: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
                [],
                |r| r.get(0),
            )
            .unwrap();
        ack_provider_events(conn, max);
    }

    fn mark_thread_deleted_manual(conn: &rusqlite::Connection, thread_id: &str) {
        conn.execute(
            "UPDATE projection_threads SET deleted_at = '2020-01-01T00:00:00.000Z' \
             WHERE thread_id = ?1",
            [thread_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, actor_kind, payload_json, metadata_json) \
             VALUES (?1, 'thread', ?2, 1000, 'thread.deleted', '2020-01-01T00:00:00.000Z', \
                     'manual-delete:test', 'user', ?3, '{}')",
            params![
                format!("delete-{thread_id}"),
                thread_id,
                json!({
                    "threadId": thread_id,
                    "deletedAt": "2020-01-01T00:00:00.000Z",
                })
                .to_string(),
            ],
        )
        .unwrap();
    }

    fn insert_user_message(
        conn: &rusqlite::Connection,
        message_id: &str,
        thread_id: &str,
        created_at: &str,
    ) {
        conn.execute(
            "INSERT INTO projection_thread_messages \
             (message_id, thread_id, turn_id, role, text, is_streaming, source, created_at, updated_at) \
             VALUES (?1, ?2, NULL, 'user', 'hello', 0, 'native', ?3, ?3)",
            params![message_id, thread_id, created_at],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_deleted_turn(
        conn: &rusqlite::Connection,
        thread_id: &str,
        provider: Option<&str>,
        instance_id: Option<&str>,
        model: Option<&str>,
        reasoning: Option<&str>,
        turn_count: i64,
    ) {
        conn.execute(
            "INSERT INTO profile_stats_deleted_turns \
             (thread_id, provider, model, reasoning, turn_count, provider_instance_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![thread_id, provider, model, reasoning, turn_count, instance_id],
        )
        .unwrap();
    }

    fn profile_stats() -> Value {
        get_profile_stats(&json!({"utcOffsetMinutes": 0})).expect("profile stats")
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_claude_observation(
        conn: &rusqlite::Connection,
        activity_id: &str,
        sequence: i64,
        thread: &str,
        turn: Option<&str>,
        created_at: &str,
        message_id: &str,
        cache_read_tokens: i64,
        metadata: Value,
    ) {
        let mut cache = metadata.as_object().cloned().unwrap_or_default();
        cache.insert(
            "lastRequest".into(),
            json!({
                "messageId": message_id,
                "cacheReadInputTokens": cache_read_tokens,
            }),
        );
        let payload = json!({"claudeCache": Value::Object(cache)});
        conn.execute(
            "INSERT INTO projection_thread_activities \
             (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
             VALUES (?1,?2,?3,'info','context-window.updated','context window',?4,?5,?6)",
            params![
                activity_id,
                thread,
                turn,
                payload.to_string(),
                created_at,
                sequence,
            ],
        )
        .unwrap();
    }

    fn claude_usage_payload(tokens: i64) -> Value {
        json!({
            "provider": "claudeAgent",
            "tokenAccountingVersion": 1,
            "modelUsage": {"claude-sonnet": {"inputTokens": tokens}}
        })
    }

    fn claude_token_rows(out: &Value) -> Vec<(String, f64, f64)> {
        let mut rows: Vec<(String, f64, f64)> = out["tokens"]
            .as_array()
            .expect("token rows")
            .iter()
            .filter(|row| row["provider"] == "claudeAgent")
            .map(|row| {
                (
                    row["hour"].as_str().unwrap_or("").to_string(),
                    row["tokens"].as_f64().unwrap_or(-1.0),
                    row["cacheReadTokens"].as_f64().unwrap_or(-1.0),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    fn usage_analytics(from: &str, to: &str) -> Value {
        get_usage_analytics(&json!({"from": from, "to": to})).expect("usage analytics")
    }

    #[test]
    fn reported_cost_covers_only_its_turn_and_zero_is_a_real_report() {
        let _lock = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let home = HomeGuard::new("synara-mixed-turns");
        let dir = home.dir.join("userdata/usage-pricing");
        std::fs::create_dir_all(&dir).unwrap();
        let mut document = json!({});
        for id in 0..100 {
            document[format!("gpt-test-{id}")] = json!({
                "input_cost_per_token": 0.01, "output_cost_per_token": 0.02,
                "input_cost_per_token_above_1k_tokens": 0.03
            });
        }
        let prices = json!({"document":document,"fetchedAt":crate::todo::iso_from_ms(now_ms() as i64)});
        std::fs::write(dir.join("litellm-prices.json"), prices.to_string()).unwrap();
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_and_thread(&conn, "t", "codex", "gpt-test-1");
        for (index, cost) in [Some(0.75), Some(0.), None].into_iter().enumerate() {
            let sequence = index as i64 + 1;
            let turn = format!("turn-{index}");
            insert_turn_start_payload(&conn, sequence, "t", json!({
                "turnId": turn, "modelSelection":{"provider":"codex", "model":"gpt-test-1"}
            }));
            insert_completed(&conn, sequence, "t", &turn, "2026-01-01T00:01:00.000Z", json!({
                "provider":"codex", "totalCostUsd":cost,
                "modelUsage":{"gpt-test-1":{"inputTokens":1100,"outputTokens":5}}
            }));
        }
        let stats = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-02T00:00:00.000Z");
        let costs = stats["costs"].as_array().unwrap();
        assert_eq!(costs.len(), 2, "{stats}");
        for (source, expected) in [("reported", 0.75), ("estimated", 33.10)] {
            let cost = costs.iter().find(|row| row["source"] == source).unwrap();
            assert!((cost["costUsd"].as_f64().unwrap() - expected).abs() < 1e-8, "{stats}");
        }
    }

    #[test]
    fn claude_usage_accounting_requires_token_accounting_version_one() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-accounting");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO projection_projects \
                 (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
                 VALUES ('project-1','project','Project','/repo/project','[]','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, created_at, updated_at, model_selection_json) \
                 VALUES ('thread-1','project-1','Thread','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',?1)",
                [json!({"provider":"claudeAgent","model":"claude-sonnet"}).to_string()],
            )
            .unwrap();
            for (index, turn) in ["turn-1", "turn-2", "turn-3", "turn-4", "turn-5", "turn-6", "turn-7"]
                .iter()
                .enumerate()
            {
                insert_turn_start(
                    &conn,
                    index as i64 + 1,
                    "thread-1",
                    turn,
                    if *turn == "turn-6" { "cursor" } else { "claudeAgent" },
                );
            }
            insert_completed(
                &conn,
                1,
                "thread-1",
                "turn-1",
                "2026-01-01T00:01:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "totalCostUsd": 0.5,
                    "modelUsage": {
                        "claude-sonnet": {
                            "inputTokens": 10,
                            "outputTokens": 5,
                            "cacheReadInputTokens": 4,
                            "cacheCreationInputTokens": 3
                        }
                    }
                }),
            );
            insert_completed(
                &conn,
                2,
                "thread-1",
                "turn-2",
                "2026-01-01T00:02:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "totalCostUsd": 2.0,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );
            insert_completed(
                &conn,
                3,
                "thread-1",
                "turn-3",
                "2026-01-01T00:03:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 2,
                    "totalCostUsd": 3.0,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 200}}
                }),
            );
            insert_completed(
                &conn,
                4,
                "thread-1",
                "turn-4",
                "2026-01-01T00:20:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 70,
                    "mainLoopCacheReadTokens": 30
                }),
            );
            insert_completed(
                &conn,
                5,
                "thread-1",
                "turn-5",
                "2026-01-01T00:21:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "cumulativeCostUsd": 2.0
                }),
            );
            insert_completed(
                &conn,
                6,
                "thread-1",
                "turn-6",
                "2026-01-01T00:22:00.000Z",
                json!({"provider": "cursor", "totalCostUsd": 1.5}),
            );
            insert_completed(
                &conn,
                7,
                "thread-1",
                "turn-7",
                "2026-01-01T02:00:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "totalCostUsd": 9.0,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 900}}
                }),
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T01:00:00.000Z",
        }))
        .expect("usage analytics");
        let tokens = out["tokens"].as_array().expect("token rows");
        let claude_tokens: Vec<&Value> = tokens
            .iter()
            .filter(|row| row["provider"] == "claudeAgent")
            .collect();
        assert_eq!(claude_tokens.len(), 2, "only versioned Claude rows count: {tokens:?}");
        assert_eq!(claude_tokens[0]["tokens"], json!(22));
        assert_eq!(claude_tokens[0]["cacheReadTokens"], json!(4));
        assert_eq!(claude_tokens[1]["tokens"], json!(70));
        assert_eq!(claude_tokens[1]["cacheReadTokens"], json!(30));
        assert!(
            tokens.iter().all(|row| row["tokens"] != 900),
            "rows outside the requested window are excluded: {tokens:?}"
        );

        let costs = out["costs"].as_array().expect("cost rows");
        let claude_cost: f64 = costs
            .iter()
            .filter(|row| row["provider"] == "claudeAgent")
            .map(|row| row["costUsd"].as_f64().unwrap_or(0.0))
            .sum();
        let cursor_cost: f64 = costs
            .iter()
            .filter(|row| row["provider"] == "cursor")
            .map(|row| row["costUsd"].as_f64().unwrap_or(0.0))
            .sum();
        assert_eq!(claude_cost, 0.5, "unversioned/newer/cumulative Claude costs excluded: {costs:?}");
        assert_eq!(cursor_cost, 1.5, "non-Claude costs still count: {costs:?}");
    }

    #[test]
    fn claude_duplicate_completions_rank_latest_row_for_tokens_and_costs() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-duplicates");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO projection_projects \
                 (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
                 VALUES ('project-1','project','Project','/repo/project','[]','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, created_at, updated_at, model_selection_json) \
                 VALUES ('thread-1','project-1','Thread','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',?1)",
                [json!({"provider":"claudeAgent","model":"claude-sonnet"}).to_string()],
            )
            .unwrap();
            for (index, turn) in ["turn-seq", "turn-created", "turn-activity"]
                .iter()
                .enumerate()
            {
                insert_turn_start(&conn, index as i64 + 1, "thread-1", turn, "claudeAgent");
            }
            let completed = |tokens: i64, cost: f64| {
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "totalCostUsd": cost,
                    "modelUsage": {"claude-sonnet": {"inputTokens": tokens}}
                })
            };
            // Sequence DESC wins even when the older row has a later timestamp.
            insert_completed_activity(
                &conn,
                "comp-seq-old",
                1,
                "thread-1",
                "turn-seq",
                "2026-01-01T00:01:00.000Z",
                completed(999, 9.0),
            );
            insert_completed_activity(
                &conn,
                "comp-seq-new",
                2,
                "thread-1",
                "turn-seq",
                "2026-01-01T00:00:00.000Z",
                completed(20, 0.25),
            );
            // Same sequence: created_at DESC wins.
            insert_completed_activity(
                &conn,
                "comp-created-old",
                3,
                "thread-1",
                "turn-created",
                "2026-01-01T00:10:00.000Z",
                completed(888, 8.0),
            );
            insert_completed_activity(
                &conn,
                "comp-created-new",
                3,
                "thread-1",
                "turn-created",
                "2026-01-01T00:11:00.000Z",
                completed(30, 0.5),
            );
            // Same sequence and timestamp: activity_id DESC wins.
            insert_completed_activity(
                &conn,
                "comp-id-a",
                4,
                "thread-1",
                "turn-activity",
                "2026-01-01T00:12:00.000Z",
                completed(777, 7.0),
            );
            insert_completed_activity(
                &conn,
                "comp-id-z",
                4,
                "thread-1",
                "turn-activity",
                "2026-01-01T00:12:00.000Z",
                completed(40, 0.75),
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T01:00:00.000Z",
        }))
        .expect("usage analytics");
        let tokens = out["tokens"].as_array().expect("token rows");
        let claude_tokens: Vec<&Value> = tokens
            .iter()
            .filter(|row| row["provider"] == "claudeAgent")
            .collect();
        assert_eq!(claude_tokens.len(), 1, "duplicates count once: {tokens:?}");
        assert_eq!(claude_tokens[0]["tokens"], json!(90));
        let costs = out["costs"].as_array().expect("cost rows");
        let claude_cost: f64 = costs
            .iter()
            .filter(|row| row["provider"] == "claudeAgent")
            .map(|row| row["costUsd"].as_f64().unwrap_or(0.0))
            .sum();
        assert_eq!(claude_cost, 1.5, "only winning completion costs: {costs:?}");
        assert!(
            tokens
                .iter()
                .all(|row| !matches!(row["tokens"].as_f64(), Some(777.0 | 888.0 | 999.0))),
            "superseded completions are ignored: {tokens:?}"
        );
    }

    #[test]
    fn claude_main_loop_cache_read_falls_back_to_request_cache_reads() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-cache-reads");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO projection_projects \
                 (project_id, kind, title, workspace_root, scripts_json, created_at, updated_at) \
                 VALUES ('project-1','project','Project','/repo/project','[]','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_threads \
                 (thread_id, project_id, title, created_at, updated_at, model_selection_json) \
                 VALUES ('thread-1','project-1','Thread','2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',?1)",
                [json!({"provider":"claudeAgent","model":"claude-sonnet"}).to_string()],
            )
            .unwrap();
            for (index, turn) in ["turn-a", "turn-b", "turn-c", "turn-d"].iter().enumerate() {
                insert_turn_start(&conn, index as i64 + 1, "thread-1", turn, "claudeAgent");
            }
            insert_completed(
                &conn,
                1,
                "thread-1",
                "turn-a",
                "2026-01-01T00:01:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 70
                }),
            );
            insert_completed(
                &conn,
                2,
                "thread-1",
                "turn-b",
                "2026-01-01T00:16:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 60,
                    "mainLoopCacheReadTokens": 5
                }),
            );
            insert_completed(
                &conn,
                3,
                "thread-1",
                "turn-c",
                "2026-01-01T00:31:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 30,
                    "mainLoopCacheReadTokens": 0
                }),
            );
            insert_completed(
                &conn,
                4,
                "thread-1",
                "turn-d",
                "2026-01-01T00:46:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 20
                }),
            );
            // turn-a: response a1 repeats; only its first observation counts (25 + 10).
            insert_context_window(
                &conn,
                "ctx-a1",
                1,
                "thread-1",
                "turn-a",
                "2026-01-01T00:00:10.000Z",
                "resp-a1",
                25,
            );
            insert_context_window(
                &conn,
                "ctx-a1-repeat",
                2,
                "thread-1",
                "turn-a",
                "2026-01-01T00:00:20.000Z",
                "resp-a1",
                999,
            );
            insert_context_window(
                &conn,
                "ctx-a2",
                3,
                "thread-1",
                "turn-a",
                "2026-01-01T00:00:30.000Z",
                "resp-a2",
                10,
            );
            // turn-b: mainLoopCacheReadTokens is present, so request reads do not apply.
            insert_context_window(
                &conn,
                "ctx-b1",
                4,
                "thread-1",
                "turn-b",
                "2026-01-01T00:15:10.000Z",
                "resp-b1",
                50,
            );
            // turn-c: an explicit zero is still present and blocks the fallback.
            insert_context_window(
                &conn,
                "ctx-c1",
                5,
                "thread-1",
                "turn-c",
                "2026-01-01T00:30:10.000Z",
                "resp-c1",
                20,
            );
            // turn-d: the fallback is clamped to main tokens.
            insert_context_window(
                &conn,
                "ctx-d1",
                6,
                "thread-1",
                "turn-d",
                "2026-01-01T00:45:10.000Z",
                "resp-d1",
                50,
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T01:00:00.000Z",
        }))
        .expect("usage analytics");
        let tokens = out["tokens"].as_array().expect("token rows");
        let mut rows: Vec<(String, f64, f64)> = tokens
            .iter()
            .map(|row| {
                (
                    row["hour"].as_str().unwrap_or("").to_string(),
                    row["tokens"].as_f64().unwrap_or(-1.0),
                    row["cacheReadTokens"].as_f64().unwrap_or(-1.0),
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            rows,
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 70.0, 35.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 60.0, 5.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 30.0, 0.0),
                ("2026-01-01T00:45:00.000Z".to_string(), 20.0, 20.0),
            ],
            "request cache reads fill in only when mainLoopCacheReadTokens is absent: {tokens:?}"
        );
    }

    #[test]
    fn claude_resumed_generation_withholds_first_completed_turn_only() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-resumed-first");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-1", "claudeAgent", "claude-sonnet");
            let process_1 = || {
                json!({"processId": "process-1", "lifecycleGeneration": "gen-1", "nativeSessionId": "session-1"})
            };
            let process_2 = || {
                json!({"processId": "process-2", "lifecycleGeneration": "gen-2", "nativeSessionId": "session-1"})
            };
            insert_claude_observation(
                &conn,
                "ctx-t1",
                1,
                "thread-1",
                Some("t1"),
                "2026-01-01T00:00:10.000Z",
                "msg-t1",
                5,
                process_1(),
            );
            insert_completed(
                &conn,
                1,
                "thread-1",
                "t1",
                "2026-01-01T00:01:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 95, "cacheReadInputTokens": 5}}
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-t2",
                2,
                "thread-1",
                Some("t2"),
                "2026-01-01T00:15:10.000Z",
                "msg-t2",
                0,
                process_1(),
            );
            insert_completed(
                &conn,
                2,
                "thread-1",
                "t2",
                "2026-01-01T00:16:00.000Z",
                claude_usage_payload(200),
            );
            // Process two resumes session-1: its first result restores earlier usage.
            insert_claude_observation(
                &conn,
                "ctx-t3",
                3,
                "thread-1",
                Some("t3"),
                "2026-01-01T00:30:10.000Z",
                "msg-t3",
                40,
                process_2(),
            );
            insert_completed(
                &conn,
                3,
                "thread-1",
                "t3",
                "2026-01-01T00:31:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 60,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 600}}
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-t4",
                4,
                "thread-1",
                Some("t4"),
                "2026-01-01T00:45:10.000Z",
                "msg-t4",
                0,
                process_2(),
            );
            insert_completed(
                &conn,
                4,
                "thread-1",
                "t4",
                "2026-01-01T00:46:00.000Z",
                claude_usage_payload(400),
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T01:00:00.000Z",
        }))
        .expect("usage analytics");
        let rows = claude_token_rows(&out);
        assert_eq!(
            rows,
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 100.0, 5.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 200.0, 0.0),
                // First turn of resumed process: restored 600 withheld, main loop counts.
                ("2026-01-01T00:30:00.000Z".to_string(), 60.0, 40.0),
                ("2026-01-01T00:45:00.000Z".to_string(), 400.0, 0.0),
            ],
            "only the resumed generation's first completed turn is withheld: {:?}",
            out["tokens"]
        );
        assert!(
            rows.iter().all(|row| row.1 != 600.0),
            "restored cumulative modelUsage must not count"
        );
    }

    #[test]
    fn claude_separate_native_sessions_processes_and_threads_do_not_resume() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-separate-generations");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-1", "claudeAgent", "claude-sonnet");
            insert_project_and_thread(&conn, "thread-2", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-t1",
                1,
                "thread-1",
                Some("t1"),
                "2026-01-01T00:00:10.000Z",
                "msg-t1",
                0,
                json!({"processId": "process-1", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                1,
                "thread-1",
                "t1",
                "2026-01-01T00:02:00.000Z",
                claude_usage_payload(100),
            );
            // A different native session is a fresh session, not a resume.
            insert_claude_observation(
                &conn,
                "ctx-t2",
                2,
                "thread-1",
                Some("t2"),
                "2026-01-01T00:15:10.000Z",
                "msg-t2",
                0,
                json!({"processId": "process-2", "nativeSessionId": "session-2"}),
            );
            insert_completed(
                &conn,
                2,
                "thread-1",
                "t2",
                "2026-01-01T00:17:00.000Z",
                claude_usage_payload(600),
            );
            insert_claude_observation(
                &conn,
                "ctx-t3",
                3,
                "thread-1",
                Some("t3"),
                "2026-01-01T00:30:10.000Z",
                "msg-t3",
                0,
                json!({"processId": "process-2", "nativeSessionId": "session-2"}),
            );
            insert_completed(
                &conn,
                3,
                "thread-1",
                "t3",
                "2026-01-01T00:32:00.000Z",
                claude_usage_payload(200),
            );
            // The same process/session in another thread is not a resume.
            insert_claude_observation(
                &conn,
                "ctx-u1",
                4,
                "thread-2",
                Some("u1"),
                "2026-01-01T00:45:10.000Z",
                "msg-u1",
                0,
                json!({"processId": "process-2", "nativeSessionId": "session-2"}),
            );
            insert_completed(
                &conn,
                4,
                "thread-2",
                "u1",
                "2026-01-01T00:47:00.000Z",
                claude_usage_payload(300),
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T01:00:00.000Z",
        }))
        .expect("usage analytics");
        assert_eq!(
            claude_token_rows(&out),
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 100.0, 0.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 600.0, 0.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 200.0, 0.0),
                ("2026-01-01T00:45:00.000Z".to_string(), 300.0, 0.0),
            ],
            "separate native sessions, threads, and first generations keep modelUsage: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_legacy_lifecycle_generation_fallback_detects_resume() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-legacy-generation");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-1", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-t1",
                1,
                "thread-1",
                Some("t1"),
                "2026-01-01T00:00:10.000Z",
                "msg-t1",
                0,
                json!({"lifecycleGeneration": "gen-1", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                1,
                "thread-1",
                "t1",
                "2026-01-01T00:01:00.000Z",
                claude_usage_payload(100),
            );
            insert_claude_observation(
                &conn,
                "ctx-t2",
                2,
                "thread-1",
                Some("t2"),
                "2026-01-01T00:15:10.000Z",
                "msg-t2",
                20,
                json!({"lifecycleGeneration": "gen-2", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                2,
                "thread-1",
                "t2",
                "2026-01-01T00:16:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 50,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 500}}
                }),
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T01:00:00.000Z",
        }))
        .expect("usage analytics");
        let rows = claude_token_rows(&out);
        assert_eq!(
            rows,
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 100.0, 0.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 50.0, 20.0),
            ],
            "legacy lifecycle generations detect the same resumed process: {:?}",
            out["tokens"]
        );
        assert!(rows.iter().all(|row| row.1 != 500.0));
    }

    #[test]
    fn claude_missing_or_invalid_generation_metadata_does_not_withhold() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-invalid-generation");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-1", "claudeAgent", "claude-sonnet");
            // Missing both processId and lifecycleGeneration.
            insert_claude_observation(
                &conn,
                "ctx-t1",
                1,
                "thread-1",
                Some("t1"),
                "2026-01-01T00:00:10.000Z",
                "msg-t1",
                0,
                json!({"nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                1,
                "thread-1",
                "t1",
                "2026-01-01T00:02:00.000Z",
                claude_usage_payload(100),
            );
            // Empty-string processId is rejected by NULLIF; no lifecycleGeneration.
            insert_claude_observation(
                &conn,
                "ctx-t2",
                2,
                "thread-1",
                Some("t2"),
                "2026-01-01T00:15:10.000Z",
                "msg-t2",
                0,
                json!({"processId": "", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                2,
                "thread-1",
                "t2",
                "2026-01-01T00:17:00.000Z",
                claude_usage_payload(200),
            );
            // Non-text processId is ignored.
            insert_claude_observation(
                &conn,
                "ctx-t3",
                3,
                "thread-1",
                Some("t3"),
                "2026-01-01T00:30:10.000Z",
                "msg-t3",
                0,
                json!({"processId": 123, "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                3,
                "thread-1",
                "t3",
                "2026-01-01T00:32:00.000Z",
                claude_usage_payload(300),
            );
            // Missing nativeSessionId cannot establish a generation start.
            insert_claude_observation(
                &conn,
                "ctx-t4",
                4,
                "thread-1",
                Some("t4"),
                "2026-01-01T00:45:10.000Z",
                "msg-t4",
                0,
                json!({"processId": "proc-a"}),
            );
            insert_completed(
                &conn,
                4,
                "thread-1",
                "t4",
                "2026-01-01T00:47:00.000Z",
                claude_usage_payload(400),
            );
            insert_claude_observation(
                &conn,
                "ctx-t5",
                5,
                "thread-1",
                Some("t5"),
                "2026-01-01T01:00:10.000Z",
                "msg-t5",
                0,
                json!({"processId": "proc-b"}),
            );
            insert_completed(
                &conn,
                5,
                "thread-1",
                "t5",
                "2026-01-01T01:02:00.000Z",
                claude_usage_payload(500),
            );
            // Malformed payloads: non-object claudeCache and invalid JSON.
            for (activity_id, sequence, payload) in [
                ("ctx-t6a", 6, json!({"claudeCache": 5}).to_string()),
                ("ctx-t6b", 7, "not-json".to_string()),
            ] {
                conn.execute(
                    "INSERT INTO projection_thread_activities \
                     (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
                     VALUES (?1,'thread-1','t6','info','context-window.updated','context window',?2,?3,?4)",
                    params![
                        activity_id,
                        payload,
                        if activity_id == "ctx-t6a" {
                            "2026-01-01T01:15:10.000Z"
                        } else {
                            "2026-01-01T01:15:20.000Z"
                        },
                        sequence,
                    ],
                )
                .unwrap();
            }
            insert_completed(
                &conn,
                6,
                "thread-1",
                "t6",
                "2026-01-01T01:17:00.000Z",
                claude_usage_payload(600),
            );
        }

        let out = get_usage_analytics(&json!({
            "from": "2026-01-01T00:00:00.000Z",
            "to": "2026-01-01T02:00:00.000Z",
        }))
        .expect("usage analytics");
        assert_eq!(
            claude_token_rows(&out),
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 100.0, 0.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 200.0, 0.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 300.0, 0.0),
                ("2026-01-01T00:45:00.000Z".to_string(), 400.0, 0.0),
                ("2026-01-01T01:00:00.000Z".to_string(), 500.0, 0.0),
                ("2026-01-01T01:15:00.000Z".to_string(), 600.0, 0.0),
            ],
            "missing or malformed generation metadata never withholds modelUsage: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_child_counted_by_trusted_parent_result() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-trusted");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-parent", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "thread-child",
                "thread-parent",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                1,
                "thread-child",
                "child-turn",
                "2026-01-01T00:05:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 50}}
                }),
            );
            insert_completed(
                &conn,
                2,
                "thread-parent",
                "parent-turn",
                "2026-01-01T00:10:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        assert_eq!(
            claude_token_rows(&out),
            vec![("2026-01-01T00:00:00.000Z".to_string(), 100.0, 0.0)],
            "trusted parent result accounts for the child: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_child_retained_after_interrupted_resultless_or_untrusted_parent() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-retained");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "parent-int", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-int",
                "parent-int",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                1,
                "child-int",
                "child-int-turn",
                "2026-01-01T00:02:00.000Z",
                claude_usage_payload(51),
            );
            insert_completed(
                &conn,
                2,
                "parent-int",
                "parent-int-turn",
                "2026-01-01T00:06:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true
                }),
            );
            insert_project_and_thread(&conn, "parent-rless", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-rless",
                "parent-rless",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                3,
                "child-rless",
                "child-rless-turn",
                "2026-01-01T00:17:00.000Z",
                claude_usage_payload(52),
            );
            insert_completed(
                &conn,
                4,
                "parent-rless",
                "parent-rless-turn",
                "2026-01-01T00:21:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": false
                }),
            );
            insert_project_and_thread(&conn, "parent-version", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-version",
                "parent-version",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                5,
                "child-version",
                "child-version-turn",
                "2026-01-01T00:32:00.000Z",
                claude_usage_payload(53),
            );
            insert_completed(
                &conn,
                6,
                "parent-version",
                "parent-version-turn",
                "2026-01-01T00:36:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 2,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 800}}
                }),
            );
            insert_project_and_thread(&conn, "parent-zero", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-zero",
                "parent-zero",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                7,
                "child-zero",
                "child-zero-turn",
                "2026-01-01T00:47:00.000Z",
                claude_usage_payload(54),
            );
            insert_completed(
                &conn,
                8,
                "parent-zero",
                "parent-zero-turn",
                "2026-01-01T00:51:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 0}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        assert_eq!(
            claude_token_rows(&out),
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 51.0, 0.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 52.0, 0.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 53.0, 0.0),
                ("2026-01-01T00:45:00.000Z".to_string(), 54.0, 0.0),
            ],
            "children stay counted when their parent result does not retain usage: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_child_retained_after_withheld_parent_result() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-withheld");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "parent-withheld", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-withheld",
                "parent-withheld",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_claude_observation(
                &conn,
                "ctx-prev",
                1,
                "parent-withheld",
                None,
                "2025-12-31T23:00:00.000Z",
                "msg-prev",
                0,
                json!({
                    "processId": "proc-1",
                    "lifecycleGeneration": "gen-1",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-res",
                2,
                "parent-withheld",
                Some("resumed-turn"),
                "2026-01-01T00:30:00.000Z",
                "msg-res",
                0,
                json!({
                    "processId": "proc-2",
                    "lifecycleGeneration": "gen-2",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_completed(
                &conn,
                1,
                "child-withheld",
                "child-withheld-turn",
                "2026-01-01T00:32:00.000Z",
                claude_usage_payload(60),
            );
            insert_completed(
                &conn,
                2,
                "parent-withheld",
                "resumed-turn",
                "2026-01-01T00:34:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 999}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        let rows = claude_token_rows(&out);
        assert_eq!(
            rows,
            vec![("2026-01-01T00:30:00.000Z".to_string(), 60.0, 0.0)],
            "a withheld resumed result does not count its child: {:?}",
            out["tokens"]
        );
        assert!(rows.iter().all(|row| row.1 != 999.0));
    }

    #[test]
    fn claude_resultless_and_ambiguous_parent_completions_bound_child_spans() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-spans");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "parent-resultless", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-resultless",
                "parent-resultless",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                1,
                "child-resultless",
                "child-resultless-turn",
                "2026-01-01T00:05:00.000Z",
                claude_usage_payload(70),
            );
            insert_completed(
                &conn,
                2,
                "parent-resultless",
                "resultless-turn",
                "2026-01-01T00:10:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": false
                }),
            );
            insert_completed(
                &conn,
                3,
                "parent-resultless",
                "later-result-turn",
                "2026-01-01T00:20:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );
            insert_project_and_thread(&conn, "parent-ambiguous", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-ambiguous",
                "parent-ambiguous",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                4,
                "child-ambiguous",
                "child-ambiguous-turn",
                "2026-01-01T00:25:00.000Z",
                claude_usage_payload(80),
            );
            insert_completed(
                &conn,
                5,
                "parent-ambiguous",
                "ambiguous-turn",
                "2026-01-01T00:30:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1
                }),
            );
            insert_completed(
                &conn,
                6,
                "parent-ambiguous",
                "later-result-turn",
                "2026-01-01T00:40:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 200}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        let mut rows = claude_token_rows(&out);
        rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        assert_eq!(
            rows,
            vec![
                ("2026-01-01T00:15:00.000Z".to_string(), 180.0, 0.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 200.0, 0.0),
            ],
            "resultless completions leave the span open; ambiguous ones close it: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_child_retained_on_parent_generation_mismatch() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-generation");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "parent-gen", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-gen",
                "parent-gen",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_claude_observation(
                &conn,
                "ctx-p1",
                1,
                "parent-gen",
                Some("p1"),
                "2026-01-01T00:00:00.000Z",
                "msg-p1",
                0,
                json!({
                    "processId": "proc-1",
                    "lifecycleGeneration": "gen-1",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-p2a",
                2,
                "parent-gen",
                Some("p2a"),
                "2026-01-01T00:20:00.000Z",
                "msg-p2a",
                0,
                json!({
                    "processId": "proc-2",
                    "lifecycleGeneration": "gen-2",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-p2b",
                3,
                "parent-gen",
                Some("p2b"),
                "2026-01-01T00:25:00.000Z",
                "msg-p2b",
                0,
                json!({
                    "processId": "proc-2",
                    "lifecycleGeneration": "gen-2",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_completed(
                &conn,
                1,
                "child-gen",
                "child-gen-turn",
                "2026-01-01T00:10:00.000Z",
                claude_usage_payload(40),
            );
            insert_completed(
                &conn,
                2,
                "parent-gen",
                "p2a",
                "2026-01-01T00:21:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": false
                }),
            );
            insert_completed(
                &conn,
                3,
                "parent-gen",
                "p2b",
                "2026-01-01T00:30:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        assert_eq!(
            claude_token_rows(&out),
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 40.0, 0.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 100.0, 0.0),
            ],
            "the child ran in an earlier generation than the settling result: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_child_settlement_ordering_ties_follow_upstream() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-ties");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "parent-tie-1", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-tie-1",
                "parent-tie-1",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                1,
                "child-tie-1",
                "child-tie-1-turn",
                "2026-01-01T00:10:00.000Z",
                claude_usage_payload(50),
            );
            insert_completed(
                &conn,
                2,
                "parent-tie-1",
                "parent-tie-1-turn",
                "2026-01-01T00:10:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );
            insert_project_and_thread(&conn, "parent-tie-2", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-tie-2",
                "parent-tie-2",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                3,
                "child-tie-2",
                "child-tie-2-turn",
                "2026-01-01T00:20:00.000Z",
                claude_usage_payload(70),
            );
            insert_completed_activity(
                &conn,
                "result-a-tie",
                4,
                "parent-tie-2",
                "tie-a",
                "2026-01-01T00:20:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 2,
                    "claudeResultObserved": true
                }),
            );
            insert_completed_activity(
                &conn,
                "result-b-tie",
                4,
                "parent-tie-2",
                "tie-b",
                "2026-01-01T00:20:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 80}}
                }),
            );
            insert_project_and_thread(&conn, "parent-tie-3", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-tie-3",
                "parent-tie-3",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                4,
                "child-tie-3",
                "child-tie-3-turn",
                "2026-01-01T00:30:00.000Z",
                claude_usage_payload(90),
            );
            insert_completed_activity(
                &conn,
                "result-z-tie",
                4,
                "parent-tie-3",
                "tie-z",
                "2026-01-01T00:30:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 2,
                    "claudeResultObserved": true
                }),
            );
            insert_completed_activity(
                &conn,
                "result-a-tie-3",
                5,
                "parent-tie-3",
                "tie-a3",
                "2026-01-01T00:30:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 110}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        let mut rows = claude_token_rows(&out);
        rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        assert_eq!(
            rows,
            vec![
                ("2026-01-01T00:00:00.000Z".to_string(), 100.0, 0.0),
                ("2026-01-01T00:15:00.000Z".to_string(), 150.0, 0.0),
                ("2026-01-01T00:30:00.000Z".to_string(), 200.0, 0.0),
            ],
            "a child at a result's timestamp precedes it; result ties settle by sequence then activity id: {:?}",
            out["tokens"]
        );
    }

    #[test]
    fn claude_process_generation_ties_assign_latest_generation() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-usage-child-generations");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "parent-multi", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "child-multi",
                "parent-multi",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_claude_observation(
                &conn,
                "ctx-a",
                1,
                "parent-multi",
                Some("ta"),
                "2026-01-01T00:00:00.000Z",
                "msg-ta",
                0,
                json!({
                    "processId": "proc-a",
                    "lifecycleGeneration": "gen-1",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-b",
                2,
                "parent-multi",
                Some("tb"),
                "2026-01-01T00:00:00.000Z",
                "msg-tb",
                0,
                json!({
                    "processId": "proc-b",
                    "lifecycleGeneration": "gen-1",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-result",
                3,
                "parent-multi",
                Some("result-turn"),
                "2026-01-01T00:15:00.000Z",
                "msg-result",
                0,
                json!({
                    "processId": "proc-b",
                    "lifecycleGeneration": "gen-1",
                    "nativeSessionId": "session-1"
                }),
            );
            insert_completed(
                &conn,
                1,
                "child-multi",
                "child-multi-turn",
                "2026-01-01T00:05:00.000Z",
                claude_usage_payload(60),
            );
            insert_completed(
                &conn,
                2,
                "parent-multi",
                "result-turn",
                "2026-01-01T00:20:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );
        }
        let out = usage_analytics("2026-01-01T00:00:00.000Z", "2026-01-01T01:00:00.000Z");
        assert_eq!(
            claude_token_rows(&out),
            vec![("2026-01-01T00:15:00.000Z".to_string(), 100.0, 0.0)],
            "equal process start ties order by generation and assign the latest process: {:?}",
            out["tokens"]
        );
    }

    fn profile_token_stats() -> Value {
        get_profile_token_stats(&json!({"utcOffsetMinutes": 0})).expect("profile token stats")
    }

    #[test]
    fn profile_token_stats_count_duplicate_child_and_resumed_claude_once() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-claude-accounting");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-parent", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(
                &conn,
                "thread-child",
                "thread-parent",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_turn_start(&conn, 1, "thread-parent", "parent-turn", "claudeAgent");
            insert_turn_start(&conn, 2, "thread-child", "child-turn", "claudeAgent");
            insert_turn_start(&conn, 3, "thread-parent", "dup-turn", "claudeAgent");
            insert_turn_start(&conn, 6, "thread-parent", "dup-created", "claudeAgent");
            insert_turn_start(&conn, 7, "thread-parent", "dup-id", "claudeAgent");

            // Duplicate completions for one turn: only the latest ranked row counts.
            insert_completed_activity(
                &conn,
                "dup-old",
                1,
                "thread-parent",
                "dup-turn",
                "2026-01-01T00:20:00.000Z",
                claude_usage_payload(999),
            );
            insert_completed_activity(
                &conn,
                "dup-new",
                2,
                "thread-parent",
                "dup-turn",
                "2026-01-01T00:21:00.000Z",
                claude_usage_payload(100),
            );
            // Same sequence: created_at DESC breaks the tie.
            insert_completed_activity(
                &conn,
                "dup-created-old",
                5,
                "thread-parent",
                "dup-created",
                "2026-01-01T00:22:00.000Z",
                claude_usage_payload(888),
            );
            insert_completed_activity(
                &conn,
                "dup-created-new",
                5,
                "thread-parent",
                "dup-created",
                "2026-01-01T00:23:00.000Z",
                claude_usage_payload(30),
            );
            // Same sequence and timestamp: activity_id DESC breaks the tie.
            insert_completed_activity(
                &conn,
                "dup-id-a",
                6,
                "thread-parent",
                "dup-id",
                "2026-01-01T00:24:00.000Z",
                claude_usage_payload(777),
            );
            insert_completed_activity(
                &conn,
                "dup-id-z",
                6,
                "thread-parent",
                "dup-id",
                "2026-01-01T00:24:00.000Z",
                claude_usage_payload(40),
            );
            // Child completion covered by a trusted parent result counts once.
            insert_completed(
                &conn,
                3,
                "thread-child",
                "child-turn",
                "2026-01-01T00:05:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 50}}
                }),
            );
            insert_completed(
                &conn,
                4,
                "thread-parent",
                "parent-turn",
                "2026-01-01T00:10:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 200}}
                }),
            );

            // Resumed process: the first turn of the second process withholds its
            // restored cumulative modelUsage and falls back to main-loop tokens.
            insert_project_and_thread(&conn, "thread-resumed", "claudeAgent", "claude-sonnet");
            insert_turn_start(&conn, 4, "thread-resumed", "t1", "claudeAgent");
            insert_turn_start(&conn, 5, "thread-resumed", "t2", "claudeAgent");
            insert_claude_observation(
                &conn,
                "ctx-t1",
                1,
                "thread-resumed",
                Some("t1"),
                "2026-01-01T00:00:10.000Z",
                "msg-t1",
                0,
                json!({"processId": "process-1", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                5,
                "thread-resumed",
                "t1",
                "2026-01-01T00:01:00.000Z",
                claude_usage_payload(20),
            );
            insert_claude_observation(
                &conn,
                "ctx-t2",
                2,
                "thread-resumed",
                Some("t2"),
                "2026-01-01T00:15:10.000Z",
                "msg-t2",
                40,
                json!({"processId": "process-2", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                6,
                "thread-resumed",
                "t2",
                "2026-01-01T00:16:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 60,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 600}}
                }),
            );

            // Automation-origin Claude work stays out of Profile totals.
            insert_project_and_thread(&conn, "thread-auto", "claudeAgent", "claude-sonnet");
            conn.execute(
                "INSERT INTO orchestration_events \
                 (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
                  command_id, causation_event_id, correlation_id, actor_kind, payload_json, metadata_json) \
                 VALUES ('start-auto','thread','thread-auto',1,'thread.turn-start-requested',?1,NULL,NULL,NULL,'user',?2,'{}')",
                params![
                    "2026-01-01T00:30:00.000Z",
                    json!({
                        "turnId": "auto-turn",
                        "dispatchOrigin": "automation",
                        "modelSelection": {"provider": "claudeAgent", "model": "claude-sonnet"},
                    })
                    .to_string(),
                ],
            )
            .unwrap();
            insert_completed(
                &conn,
                7,
                "thread-auto",
                "auto-turn",
                "2026-01-01T00:31:00.000Z",
                claude_usage_payload(700),
            );

            // Unversioned modelUsage is not trusted without legacy evidence.
            insert_project_and_thread(
                &conn,
                "thread-unversioned",
                "claudeAgent",
                "claude-sonnet",
            );
            insert_completed(
                &conn,
                8,
                "thread-unversioned",
                "legacy-unversioned-turn",
                "2026-01-01T00:40:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "modelUsage": {"claude-sonnet": {"inputTokens": 4000}}
                }),
            );
        }

        let stats = profile_token_stats();
        assert_eq!(stats["lifetimeTotalTokens"], json!(450.0), "{stats}");
        assert_eq!(stats["peakDay"], json!("2026-01-01"), "{stats}");
        assert_eq!(stats["peakDayTokens"], json!(450.0), "{stats}");
        assert_eq!(
            stats["models"],
            json!([{
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet",
                "tokens": 450.0,
                "percent": 100.0,
            }]),
            "{stats}"
        );
        assert_eq!(stats["providers"], json!(["claudeAgent"]));
        assert!(
            !stats.to_string().contains("700")
                && !stats.to_string().contains("999")
                && !stats.to_string().contains("888")
                && !stats.to_string().contains("777")
                && !stats.to_string().contains("4000"),
            "automation, unversioned, and superseded completions are excluded: {stats}"
        );
    }

    #[test]
    fn profile_token_stats_trusted_model_usage_and_main_loop_fallbacks() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-trusted-usage");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-trusted", "claudeAgent", "claude-sonnet");
            insert_completed(
                &conn,
                1,
                "thread-trusted",
                "multi",
                "2026-01-04T00:01:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 99999,
                    "modelUsage": {
                        "claude-sonnet": {
                            "inputTokens": 32,
                            "outputTokens": 59,
                            "cacheReadInputTokens": 26816,
                            "cacheCreationInputTokens": 419
                        },
                        "claude-opus-4-8": {
                            "inputTokens": 900,
                            "outputTokens": 100
                        }
                    }
                }),
            );
            insert_completed(
                &conn,
                2,
                "thread-trusted",
                "compact",
                "2026-01-04T00:02:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "modelUsage": {
                        "claude-sonnet": {
                            "inputTokens": 900,
                            "outputTokens": 100,
                            "totalTokens": 1000,
                            "cacheReadInputTokens": 800,
                            "cacheCreationInputTokens": 60
                        }
                    }
                }),
            );
            insert_completed(
                &conn,
                3,
                "thread-trusted",
                "fallback",
                "2026-01-04T00:03:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 250,
                    "modelUsage": {"claude-sonnet": "unusable"}
                }),
            );
            insert_completed(
                &conn,
                4,
                "thread-trusted",
                "legacy",
                "2026-01-04T00:04:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "modelUsage": {"claude-sonnet": {"inputTokens": 5000}}
                }),
            );
            insert_completed(
                &conn,
                5,
                "thread-trusted",
                "unrecoverable",
                "2026-01-04T00:05:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "modelUsage": {"claude-sonnet": {"inputTokens": 7000}}
                }),
            );
            insert_completed(
                &conn,
                6,
                "thread-trusted",
                "empty-key",
                "2026-01-04T00:06:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "modelUsage": {"": {"inputTokens": 40}}
                }),
            );
            conn.execute(
                "INSERT INTO profile_stats_claude_legacy_usage (thread_id, turn_id, tokens) \
                 VALUES ('thread-trusted', 'legacy', 80), ('orphan-thread', 'orphan-turn', 5000)",
                [],
            )
            .unwrap();
        }

        let stats = profile_token_stats();
        assert_eq!(stats["lifetimeTotalTokens"], json!(29696.0), "{stats}");
        assert_eq!(stats["peakDay"], json!("2026-01-04"), "{stats}");
        assert_eq!(stats["peakDayTokens"], json!(29696.0), "{stats}");
        let models = stats["models"].as_array().expect("models");
        assert_eq!(models.len(), 2, "{stats}");
        assert_eq!(models[0]["provider"], json!("claudeAgent"));
        assert_eq!(models[0]["instanceId"], json!("claudeAgent"));
        assert_eq!(models[0]["model"], json!("claude-sonnet"));
        assert_eq!(models[0]["tokens"], json!(28696.0));
        assert_eq!(models[1]["model"], json!("claude-opus-4-8"));
        assert_eq!(models[1]["tokens"], json!(1000.0));
        assert!(
            !stats.to_string().contains("99999")
                && !stats.to_string().contains("5000")
                && !stats.to_string().contains("7000"),
            "main loop does not override modelUsage, and untrusted legacy data is excluded: {stats}"
        );
    }

    #[test]
    fn profile_token_stats_withhold_resumed_turn_and_track_generation_identity() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-generation-identity");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();

            // A later process in the same thread and native session resumes.
            insert_project_and_thread(&conn, "thread-proc", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-proc-t1",
                1,
                "thread-proc",
                Some("t1"),
                "2026-01-01T00:00:10.000Z",
                "msg-proc-t1",
                0,
                json!({"processId": "process-1", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                1,
                "thread-proc",
                "t1",
                "2026-01-01T00:01:00.000Z",
                claude_usage_payload(100),
            );
            insert_claude_observation(
                &conn,
                "ctx-proc-t2",
                2,
                "thread-proc",
                Some("t2"),
                "2026-01-01T00:15:10.000Z",
                "msg-proc-t2",
                40,
                json!({"processId": "process-2", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                2,
                "thread-proc",
                "t2",
                "2026-01-01T00:16:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 60,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 600}}
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-proc-t3",
                3,
                "thread-proc",
                Some("t3"),
                "2026-01-01T00:20:10.000Z",
                "msg-proc-t3",
                0,
                json!({"processId": "process-2", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                3,
                "thread-proc",
                "t3",
                "2026-01-01T00:21:00.000Z",
                claude_usage_payload(200),
            );

            // A different native session is a fresh process.
            insert_project_and_thread(&conn, "thread-fresh", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-fresh",
                1,
                "thread-fresh",
                Some("f1"),
                "2026-01-01T00:25:10.000Z",
                "msg-fresh",
                0,
                json!({"processId": "process-3", "nativeSessionId": "session-2"}),
            );
            insert_completed(
                &conn,
                4,
                "thread-fresh",
                "f1",
                "2026-01-01T00:26:00.000Z",
                claude_usage_payload(300),
            );

            // The same process and session in another thread is not a resume.
            insert_project_and_thread(&conn, "thread-other", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-other",
                1,
                "thread-other",
                Some("o1"),
                "2026-01-01T00:30:10.000Z",
                "msg-other",
                0,
                json!({"processId": "process-4", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                5,
                "thread-other",
                "o1",
                "2026-01-01T00:31:00.000Z",
                claude_usage_payload(400),
            );

            // Legacy lifecycle generations detect a resume without process IDs.
            insert_project_and_thread(&conn, "thread-legacy-gen", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-legacy-1",
                1,
                "thread-legacy-gen",
                Some("l1"),
                "2026-01-01T00:00:10.000Z",
                "msg-l1",
                0,
                json!({"lifecycleGeneration": "gen-1", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                6,
                "thread-legacy-gen",
                "l1",
                "2026-01-01T00:01:00.000Z",
                claude_usage_payload(100),
            );
            insert_claude_observation(
                &conn,
                "ctx-legacy-2",
                2,
                "thread-legacy-gen",
                Some("l2"),
                "2026-01-01T00:15:10.000Z",
                "msg-l2",
                0,
                json!({"lifecycleGeneration": "gen-2", "nativeSessionId": "session-1"}),
            );
            insert_completed(
                &conn,
                7,
                "thread-legacy-gen",
                "l2",
                "2026-01-01T00:16:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 50,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 500}}
                }),
            );

            // Missing generation metadata never implies a new process.
            insert_project_and_thread(&conn, "thread-missing", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-missing",
                1,
                "thread-missing",
                Some("m1"),
                "2026-01-01T00:00:10.000Z",
                "msg-missing",
                0,
                json!({"nativeSessionId": "session-9"}),
            );
            insert_completed(
                &conn,
                8,
                "thread-missing",
                "m1",
                "2026-01-01T00:01:00.000Z",
                claude_usage_payload(40),
            );

            // Process identity wins over a reused lifecycle generation.
            insert_project_and_thread(&conn, "thread-process", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-process-1",
                1,
                "thread-process",
                Some("p1"),
                "2026-01-01T00:00:10.000Z",
                "msg-p1",
                0,
                json!({
                    "processId": "process-a",
                    "lifecycleGeneration": "gen-same",
                    "nativeSessionId": "session-a"
                }),
            );
            insert_completed(
                &conn,
                9,
                "thread-process",
                "p1",
                "2026-01-01T00:01:00.000Z",
                claude_usage_payload(100),
            );
            insert_claude_observation(
                &conn,
                "ctx-process-2",
                2,
                "thread-process",
                Some("p2"),
                "2026-01-01T00:15:10.000Z",
                "msg-p2",
                0,
                json!({
                    "processId": "process-b",
                    "lifecycleGeneration": "gen-same",
                    "nativeSessionId": "session-a"
                }),
            );
            insert_completed(
                &conn,
                10,
                "thread-process",
                "p2",
                "2026-01-01T00:16:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "mainLoopTokens": 0,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 500}}
                }),
            );
        }

        let stats = profile_token_stats();
        assert_eq!(stats["lifetimeTotalTokens"], json!(1350.0), "{stats}");
        assert_eq!(stats["peakDay"], json!("2026-01-01"), "{stats}");
        assert_eq!(stats["peakDayTokens"], json!(1350.0), "{stats}");
        assert_eq!(
            stats["models"],
            json!([{
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet",
                "tokens": 1350.0,
                "percent": 100.0,
            }]),
            "{stats}"
        );
        assert!(
            !stats.to_string().contains("600") && !stats.to_string().contains("500"),
            "resumed cumulative modelUsage is withheld for each generation identity: {stats}"
        );
    }

    #[test]
    fn profile_token_stats_child_settlement_suppression_and_retention() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-child-settlement");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();

            // Trusted parent result covers the child.
            insert_project_and_thread(&conn, "p-cover", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(&conn, "c-cover", "p-cover", "claudeAgent", "claude-sonnet");
            insert_completed(
                &conn,
                1,
                "c-cover",
                "child-cover",
                "2026-01-01T00:05:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 50}}
                }),
            );
            insert_completed(
                &conn,
                2,
                "p-cover",
                "parent-cover",
                "2026-01-01T00:10:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 200}}
                }),
            );

            // Untrusted parent result leaves its child counted.
            insert_project_and_thread(&conn, "p-int", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(&conn, "c-int", "p-int", "claudeAgent", "claude-sonnet");
            insert_completed(
                &conn,
                3,
                "c-int",
                "child-int",
                "2026-01-01T00:17:00.000Z",
                claude_usage_payload(51),
            );
            insert_completed(
                &conn,
                4,
                "p-int",
                "parent-int",
                "2026-01-01T00:21:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true
                }),
            );

            // An explicitly resultless parent completion does not close the span,
            // though its own tokens still count.
            insert_project_and_thread(&conn, "p-rless", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(&conn, "c-rless", "p-rless", "claudeAgent", "claude-sonnet");
            insert_completed(
                &conn,
                5,
                "c-rless",
                "child-rless",
                "2026-01-01T00:27:00.000Z",
                claude_usage_payload(52),
            );
            insert_completed(
                &conn,
                6,
                "p-rless",
                "parent-rless",
                "2026-01-01T00:31:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": false,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 100}}
                }),
            );

            // A withheld resumed parent result cannot suppress its child.
            insert_project_and_thread(&conn, "p-resume", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(&conn, "c-resume", "p-resume", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-p-resume-prev",
                1,
                "p-resume",
                None,
                "2025-12-31T23:00:00.000Z",
                "msg-p-resume-prev",
                0,
                json!({
                    "processId": "proc-resume-1",
                    "nativeSessionId": "session-resume"
                }),
            );
            insert_claude_observation(
                &conn,
                "ctx-p-resume",
                2,
                "p-resume",
                Some("resumed-turn"),
                "2026-01-01T00:35:00.000Z",
                "msg-p-resume",
                0,
                json!({
                    "processId": "proc-resume-2",
                    "nativeSessionId": "session-resume"
                }),
            );
            insert_completed(
                &conn,
                7,
                "c-resume",
                "child-resume",
                "2026-01-01T00:37:00.000Z",
                claude_usage_payload(53),
            );
            insert_completed(
                &conn,
                8,
                "p-resume",
                "resumed-turn",
                "2026-01-01T00:40:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "mainLoopTokens": 20,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 500}}
                }),
            );

            // A later parent result from a different process generation cannot
            // absorb a child that ran during the previous process.
            insert_project_and_thread(&conn, "p-mis", "claudeAgent", "claude-sonnet");
            insert_native_child_thread(&conn, "c-mis", "p-mis", "claudeAgent", "claude-sonnet");
            insert_claude_observation(
                &conn,
                "ctx-p-mis-1",
                1,
                "p-mis",
                Some("p-mis-1"),
                "2026-01-01T01:00:10.000Z",
                "msg-p-mis-1",
                0,
                json!({"processId": "proc-mis-1", "nativeSessionId": "session-mis-1"}),
            );
            insert_completed(
                &conn,
                9,
                "p-mis",
                "p-mis-1",
                "2026-01-01T01:01:00.000Z",
                claude_usage_payload(100),
            );
            insert_claude_observation(
                &conn,
                "ctx-p-mis-2",
                2,
                "p-mis",
                Some("p-mis-2"),
                "2026-01-01T01:10:10.000Z",
                "msg-p-mis-2",
                0,
                json!({"processId": "proc-mis-2", "nativeSessionId": "session-mis-2"}),
            );
            insert_completed(
                &conn,
                10,
                "c-mis",
                "child-mis",
                "2026-01-01T01:05:00.000Z",
                claude_usage_payload(56),
            );
            insert_completed(
                &conn,
                11,
                "p-mis",
                "p-mis-2",
                "2026-01-01T01:20:00.000Z",
                json!({
                    "provider": "claudeAgent",
                    "tokenAccountingVersion": 1,
                    "claudeResultObserved": true,
                    "modelUsage": {"claude-sonnet": {"inputTokens": 300}}
                }),
            );
        }

        let stats = profile_token_stats();
        assert_eq!(stats["lifetimeTotalTokens"], json!(932.0), "{stats}");
        assert_eq!(stats["peakDay"], json!("2026-01-01"), "{stats}");
        assert_eq!(stats["peakDayTokens"], json!(932.0), "{stats}");
        assert_eq!(
            stats["models"],
            json!([{
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet",
                "tokens": 932.0,
                "percent": 100.0,
            }]),
            "{stats}"
        );
        assert!(
            !stats.to_string().contains("500"),
            "withheld resumed parent usage must not count: {stats}"
        );
    }

    #[test]
    fn profile_token_stats_preserve_versioned_deleted_tombstones_and_attached_legacy_usage() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-deleted-legacy");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            let tombstones: [(&str, &str, &str, i64, Option<&str>, Option<i64>); 3] = [
                (
                    "deleted-codex",
                    "2026-01-02T10:00:00.000Z",
                    "codex",
                    1000,
                    Some("gpt-5-codex"),
                    None,
                ),
                (
                    "deleted-claude",
                    "2026-01-02T11:00:00.000Z",
                    "claudeAgent",
                    300,
                    Some("claude-sonnet"),
                    Some(1),
                ),
                (
                    "deleted-claude-legacy",
                    "2026-01-02T12:00:00.000Z",
                    "claudeAgent",
                    9999,
                    Some("claude-sonnet"),
                    None,
                ),
            ];
            for (thread, created_at, provider, tokens, model, version) in tombstones {
                conn.execute(
                    "INSERT INTO profile_stats_deleted_tokens \
                     (thread_id, created_at, provider, tokens, model, token_accounting_version) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![thread, created_at, provider, tokens, model, version],
                )
                .unwrap();
            }
            // Legacy completion at its turn timestamp: its legacy row counts once.
            insert_project_and_thread(&conn, "thread-legacy", "claudeAgent", "claude-sonnet");
            insert_completed(
                &conn,
                1,
                "thread-legacy",
                "legacy-turn",
                "2026-01-03T09:00:00.000Z",
                json!({"provider": "claudeAgent"}),
            );
            conn.execute(
                "INSERT INTO profile_stats_claude_legacy_usage (thread_id, turn_id, tokens) \
                 VALUES ('thread-legacy', 'legacy-turn', 70), ('orphan-thread', 'orphan-turn', 500)",
                [],
            )
            .unwrap();
        }

        let stats = profile_token_stats();
        assert_eq!(stats["lifetimeTotalTokens"], json!(1370.0), "{stats}");
        assert_eq!(stats["peakDay"], json!("2026-01-02"), "{stats}");
        assert_eq!(stats["peakDayTokens"], json!(1300.0), "{stats}");
        let models = stats["models"].as_array().expect("models");
        let codex = models
            .iter()
            .find(|row| row["provider"] == "codex")
            .expect("codex model");
        assert_eq!(codex["instanceId"], json!("codex"));
        assert_eq!(codex["model"], json!("gpt-5-codex"));
        assert_eq!(codex["tokens"], json!(1000.0));
        let claude = models
            .iter()
            .find(|row| row["provider"] == "claudeAgent")
            .expect("claude model");
        assert_eq!(claude["instanceId"], json!("claudeAgent"));
        assert_eq!(claude["model"], json!("claude-sonnet"));
        assert_eq!(claude["tokens"], json!(370.0));
        assert!(
            !stats.to_string().contains("9999") && !stats.to_string().contains("500"),
            "unversioned Claude tombstones and unattached legacy rows are excluded: {stats}"
        );
    }

    #[test]
    fn profile_token_stats_build_heatmap_rolls_274_day_window_ending_today() {
        let today = "2026-06-13";
        let window_start = add_days_iso(today, -(HEATMAP_WINDOW_DAYS - 1));
        let yesterday = add_days_iso(today, -1);
        let mut counts = std::collections::HashMap::new();
        counts.insert(yesterday.clone(), (10.0, 5));
        counts.insert(window_start.clone(), (20.0, 0));
        // Outside the 274-day window: neither a cell nor an active rank input.
        counts.insert(add_days_iso(today, -HEATMAP_WINDOW_DAYS), (30.0, 0));

        let heatmap = build_heatmap(&counts, today);
        assert_eq!(heatmap.len(), 274);
        assert_eq!(heatmap[0]["day"], json!("2025-09-13"));
        assert_eq!(heatmap[0]["count"], json!(20.0));
        assert_eq!(heatmap[0]["weekday"], json!(6));
        assert_eq!(
            heatmap[0]["intensity"],
            json!(4.0),
            "outside-window 30 must not dilute the active-day rank"
        );
        assert_eq!(heatmap[273]["day"], json!("2026-06-13"));
        assert_eq!(heatmap[273]["weekday"], json!(6));
        assert_eq!(heatmap[273]["count"], json!(0.0));
        assert_eq!(heatmap[273]["intensity"], json!(0.0));
        let yesterday_cell = heatmap
            .iter()
            .find(|cell| cell["day"] == json!(yesterday))
            .expect("yesterday cell");
        assert_eq!(yesterday_cell["count"], json!(10.0));
        assert_eq!(yesterday_cell["intensity"], json!(2.0));
    }

    #[test]
    fn profile_token_stats_orders_caps_and_rounds_models_and_top_provider() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-shaping");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            let rows: [(&str, &str, &str, i64, &str); 11] = [
                ("codex", "codex", "  m01  ", 1000, "t1"),
                ("codex", "codex_work", "m04", 400, "t2"),
                ("codex", "codex", "m05", 300, "t3"),
                ("codex", "codex", "m06", 200, "t4"),
                ("codex", "codex", "m07", 100, "t5"),
                ("codex", "codex", "m08", 50, "t6"),
                ("codex", "codex", "m09", 25, "t7"),
                ("codex", "codex", "m10", 10, "t8"),
                ("claudeAgent", "claudeAgent", "m02", 500, "t9"),
                ("antigravity", "antigravity", "m03", 600, "t10"),
                // Empty model + invalid instance normalize to "unknown"; the
                // unrecognized provider is excluded from the provider ranking.
                ("weird", "bad id!", "", 300, "t11"),
            ];
            for (provider, instance, model, tokens, thread) in rows {
                conn.execute(
                    "INSERT INTO profile_stats_deleted_tokens \
                     (thread_id, created_at, provider, provider_instance_id, tokens, model) \
                     VALUES (?1, '2026-01-02T10:00:00.000Z', ?2, ?3, ?4, ?5)",
                    params![thread, provider, instance, tokens, model],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE profile_stats_deleted_tokens SET token_accounting_version = 1 \
                 WHERE provider = 'claudeAgent'",
                [],
            )
            .unwrap();
        }

        let stats = profile_token_stats();
        assert_eq!(stats["available"], json!(true), "{stats}");
        assert_eq!(stats["lifetimeTotalTokens"], json!(3485.0), "{stats}");
        assert_eq!(stats["peakDay"], json!("2026-01-02"), "{stats}");
        assert_eq!(stats["peakDayTokens"], json!(3485.0), "{stats}");
        assert_eq!(
            stats["providers"],
            json!(["codex", "antigravity", "claudeAgent"]),
            "{stats}"
        );
        assert_eq!(stats["topProvider"], json!("codex"), "{stats}");
        assert_eq!(
            stats["topProviderPercent"],
            json!(65.5),
            "provider percent denominator is known-provider tokens (3185), not lifetime (3485): {stats}"
        );
        assert_eq!(
            stats["models"],
            json!([
                {
                    "provider": "codex",
                    "instanceId": "codex",
                    "model": "m01",
                    "tokens": 1000.0,
                    "percent": 28.7,
                },
                {
                    "provider": "antigravity",
                    "instanceId": "antigravity",
                    "model": "m03",
                    "tokens": 600.0,
                    "percent": 17.2,
                },
                {
                    "provider": "claudeAgent",
                    "instanceId": "claudeAgent",
                    "model": "m02",
                    "tokens": 500.0,
                    "percent": 14.3,
                },
                {
                    "provider": "codex",
                    "instanceId": "codex_work",
                    "model": "m04",
                    "tokens": 400.0,
                    "percent": 11.5,
                },
                {
                    "provider": "codex",
                    "instanceId": "codex",
                    "model": "m05",
                    "tokens": 300.0,
                    "percent": 8.6,
                },
                {
                    "provider": "unknown",
                    "instanceId": "unknown",
                    "model": "unknown",
                    "tokens": 300.0,
                    "percent": 8.6,
                },
                {
                    "provider": "codex",
                    "instanceId": "codex",
                    "model": "m06",
                    "tokens": 200.0,
                    "percent": 5.7,
                },
                {
                    "provider": "codex",
                    "instanceId": "codex",
                    "model": "m07",
                    "tokens": 100.0,
                    "percent": 2.9,
                },
            ]),
            "{stats}"
        );
        assert_eq!(stats["heatmap"].as_array().expect("heatmap").len(), 274);
    }

    #[test]
    fn profile_token_stats_model_ties_break_by_provider_instance_and_model() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-ties");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            let rows: [(&str, &str, &str, &str); 5] = [
                ("codex", "inst-b", "B", "t1"),
                ("codex", "inst-b", "A", "t2"),
                ("codex", "inst-b", "a", "t3"),
                ("codex", "inst-a", "z", "t4"),
                ("antigravity", "inst-z", "y", "t5"),
            ];
            for (provider, instance, model, thread) in rows {
                conn.execute(
                    "INSERT INTO profile_stats_deleted_tokens \
                     (thread_id, created_at, provider, provider_instance_id, tokens, model) \
                     VALUES (?1, '2026-01-02T10:00:00.000Z', ?2, ?3, 100, ?4)",
                    params![thread, provider, instance, model],
                )
                .unwrap();
            }
        }

        let stats = profile_token_stats();
        let models = stats["models"].as_array().expect("models");
        let order: Vec<(&str, &str, &str)> = models
            .iter()
            .map(|row| {
                (
                    row["provider"].as_str().unwrap_or(""),
                    row["instanceId"].as_str().unwrap_or(""),
                    row["model"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                ("antigravity", "inst-z", "y"),
                ("codex", "inst-a", "z"),
                ("codex", "inst-b", "a"),
                ("codex", "inst-b", "A"),
                ("codex", "inst-b", "B"),
            ],
            "{stats}"
        );
        assert!(models.iter().all(|row| row["percent"] == json!(20.0)));
    }

    #[test]
    fn profile_token_stats_available_requires_positive_lifetime_tokens() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-availability");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            let rows: [(&str, &str, i64); 2] = [
                // Observed zero tokens and invalid dates are not positive lifetime rows.
                ("zero-tokens", "2026-01-02T10:00:00.000Z", 0),
                ("invalid-date", "not-a-date", 100),
            ];
            for (thread, created_at, tokens) in rows {
                conn.execute(
                    "INSERT INTO profile_stats_deleted_tokens \
                     (thread_id, created_at, provider, provider_instance_id, tokens, model) \
                     VALUES (?1, ?2, 'codex', 'codex', ?3, 'gpt-5-codex')",
                    params![thread, created_at, tokens],
                )
                .unwrap();
            }
        }

        let stats = profile_token_stats();
        assert_eq!(stats["available"], json!(false), "{stats}");
        assert_eq!(stats["lifetimeTotalTokens"], Value::Null, "{stats}");
        assert_eq!(stats["peakDay"], Value::Null, "{stats}");
        assert_eq!(stats["peakDayTokens"], Value::Null, "{stats}");
        assert_eq!(stats["providers"], json!([]), "{stats}");
        assert_eq!(stats["topProvider"], Value::Null, "{stats}");
        assert_eq!(stats["topProviderPercent"], Value::Null, "{stats}");
        assert_eq!(stats["models"], json!([]), "{stats}");
        let heatmap = stats["heatmap"].as_array().expect("heatmap");
        assert_eq!(heatmap.len(), 274);
        assert!(heatmap.iter().all(|cell| cell["count"] == json!(0.0)));

        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            conn.execute(
                "INSERT INTO profile_stats_deleted_tokens \
                 (thread_id, created_at, provider, provider_instance_id, tokens, model) \
                 VALUES ('positive', '2026-01-02T10:00:00.000Z', 'codex', 'codex', 500, 'gpt-5-codex')",
                [],
            )
            .unwrap();
        }

        let stats = profile_token_stats();
        assert_eq!(stats["available"], json!(true), "{stats}");
        assert_eq!(stats["lifetimeTotalTokens"], json!(500.0), "{stats}");
        assert_eq!(stats["topProviderPercent"], json!(100.0), "{stats}");
        assert_eq!(
            stats["models"],
            json!([{
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-5-codex",
                "tokens": 500.0,
                "percent": 100.0,
            }]),
            "{stats}"
        );
    }

    #[test]
    fn profile_stats_rolls_heatmap_and_shapes_activity_hours_and_nulls() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-activity");
        let today = local_day(now_ms(), 0.0).0;
        let yesterday = add_days_iso(&today, -1);
        let window_start = add_days_iso(&today, -(HEATMAP_WINDOW_DAYS - 1));
        let outside = add_days_iso(&today, -HEATMAP_WINDOW_DAYS);
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_and_thread(&conn, "thread-1", "codex", "gpt-5");
            conn.execute(
                "UPDATE projection_projects SET kind = 'chat' WHERE project_id = 'project-1'",
                [],
            )
            .unwrap();
            let entries = [
                ("m-today-1", format!("{today}T10:05:00.000Z")),
                ("m-today-2", format!("{today}T10:35:00.000Z")),
                ("m-yesterday", format!("{yesterday}T10:05:00.000Z")),
                ("m-window-start", format!("{window_start}T11:05:00.000Z")),
                ("m-outside", format!("{outside}T12:05:00.000Z")),
                ("m-invalid", "not-a-date".to_string()),
            ];
            for (message_id, created_at) in entries {
                insert_user_message(&conn, message_id, "thread-1", &created_at);
            }
        }

        let stats = profile_stats();
        assert_eq!(stats["activity"]["totalPromptsSent"], json!(6.0), "{stats}");
        assert_eq!(stats["activity"]["totalThreads"], json!(1.0), "{stats}");
        assert_eq!(stats["activity"]["promptsToday"], json!(2.0), "{stats}");
        assert_eq!(stats["activity"]["currentStreakDays"], json!(2), "{stats}");
        assert_eq!(stats["activity"]["longestStreakDays"], json!(2), "{stats}");
        assert_eq!(stats["timezone"]["today"], json!(today), "{stats}");
        let heatmap = stats["activity"]["heatmap"].as_array().expect("heatmap");
        assert_eq!(heatmap.len(), HEATMAP_WINDOW_DAYS as usize);
        let last = heatmap.len() - 1;
        assert_eq!(heatmap[0]["day"], json!(window_start), "{stats}");
        assert_eq!(heatmap[0]["count"], json!(1.0), "{stats}");
        assert_eq!(heatmap[0]["weekday"], json!(weekday_of(&window_start)), "{stats}");
        assert_eq!(heatmap[0]["intensity"], json!(3.0), "{stats}");
        assert_eq!(heatmap[last]["day"], json!(today), "{stats}");
        assert_eq!(heatmap[last]["count"], json!(2.0), "{stats}");
        assert_eq!(heatmap[last]["intensity"], json!(4.0), "{stats}");
        let yesterday_cell = heatmap
            .iter()
            .find(|cell| cell["day"] == json!(yesterday))
            .expect("yesterday cell");
        assert_eq!(yesterday_cell["count"], json!(1.0));
        assert_eq!(yesterday_cell["intensity"], json!(3.0));
        assert!(
            heatmap
                .iter()
                .all(|cell| cell["day"] != json!(outside)),
            "days before the window are not cells: {stats}"
        );
        assert!(
            heatmap
                .iter()
                .any(|cell| cell["count"] == json!(0.0) && cell["intensity"] == json!(0.0)),
            "the rolling window includes zero cells: {stats}"
        );
        assert_eq!(
            stats["activeHours"],
            json!({
                "startHour": 10,
                "endHour": Value::Null,
                "turnCount": 3.0,
                "label": "10 AM · Morning Arc",
            }),
            "{stats}"
        );
        assert_eq!(stats["insights"]["topProvider"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["topProviderPercent"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["topReasoning"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["topReasoningPercent"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["skillsExplored"], json!(0), "{stats}");
        assert_eq!(stats["insights"]["totalSkillsUsed"], json!(0.0), "{stats}");
        assert_eq!(stats["providerModels"], json!([]), "{stats}");
        assert_eq!(stats["skills"], json!([]), "{stats}");
        assert_eq!(stats["mostUsedSkill"], Value::Null, "{stats}");
        assert_eq!(stats["mostWorkedProject"], Value::Null, "{stats}");
        assert_eq!(stats["quota"]["status"], json!("unavailable"), "{stats}");
    }

    #[test]
    fn profile_stats_empty_database_returns_null_available_shapes() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-empty");

        let stats = profile_stats();
        assert_eq!(stats["activity"]["totalPromptsSent"], json!(0.0), "{stats}");
        assert_eq!(stats["activity"]["totalThreads"], json!(0.0), "{stats}");
        assert_eq!(stats["activity"]["promptsToday"], json!(0.0), "{stats}");
        assert_eq!(stats["activity"]["currentStreakDays"], json!(0), "{stats}");
        assert_eq!(stats["activity"]["longestStreakDays"], json!(0), "{stats}");
        let heatmap = stats["activity"]["heatmap"].as_array().expect("heatmap");
        assert_eq!(heatmap.len(), HEATMAP_WINDOW_DAYS as usize);
        assert!(
            heatmap
                .iter()
                .all(|cell| cell["count"] == json!(0.0) && cell["intensity"] == json!(0.0)),
            "{stats}"
        );
        assert_eq!(
            stats["activeHours"],
            json!({
                "startHour": Value::Null,
                "endHour": Value::Null,
                "turnCount": 0,
                "label": Value::Null,
            }),
            "{stats}"
        );
        assert_eq!(stats["insights"]["topProvider"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["topProviderPercent"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["topReasoning"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["topReasoningPercent"], Value::Null, "{stats}");
        assert_eq!(stats["insights"]["skillsExplored"], json!(0), "{stats}");
        assert_eq!(stats["insights"]["totalSkillsUsed"], json!(0.0), "{stats}");
        assert_eq!(stats["providerModels"], json!([]), "{stats}");
        assert_eq!(stats["skills"], json!([]), "{stats}");
        assert_eq!(stats["mostUsedSkill"], Value::Null, "{stats}");
        assert_eq!(stats["mostWorkedProject"], Value::Null, "{stats}");
        assert_eq!(
            stats["quota"],
            json!({
                "status": "unavailable",
                "provider": Value::Null,
                "window": Value::Null,
                "usedPercent": Value::Null,
                "resetsAt": Value::Null,
                "planName": Value::Null,
            }),
            "{stats}"
        );
    }

    #[test]
    fn profile_stats_orders_caps_and_rounds_provider_models_and_insights() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-turn-shaping");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_deleted_turn(&conn, "t1", Some("codex"), None, Some("  z  "), Some("high"), 4);
            insert_deleted_turn(&conn, "t1b", Some("codex"), None, Some("z"), Some("low"), 1);
            insert_deleted_turn(
                &conn,
                "t2",
                Some("antigravity"),
                Some("antigravity"),
                Some("y"),
                Some("high"),
                4,
            );
            insert_deleted_turn(&conn, "t3", Some("codex"), Some("codex"), Some("a"), None, 3);
            insert_deleted_turn(&conn, "t4", Some("codex"), Some("codex"), Some("A"), None, 3);
            insert_deleted_turn(&conn, "t5", Some("codex"), Some("codex"), Some("B"), None, 3);
            insert_deleted_turn(
                &conn,
                "t6",
                Some("claudeAgent"),
                Some("claudeAgent"),
                Some("m1"),
                Some("high"),
                2,
            );
            insert_deleted_turn(&conn, "t7", Some("cursor"), Some("cursor"), Some("m2"), None, 2);
            insert_deleted_turn(&conn, "t8", Some("antigravity"), Some("antigravity"), Some("m3"), None, 1);
            insert_deleted_turn(&conn, "t9", Some("codex"), Some("codex_work"), Some("m4"), None, 1);
            insert_deleted_turn(&conn, "t10", Some("codex"), Some("codex"), Some("m5"), None, 1);
            insert_deleted_turn(&conn, "t11", Some("weird"), None, None, None, 5);
        }

        let stats = profile_stats();
        let models = stats["providerModels"].as_array().expect("provider models");
        assert_eq!(models.len(), 8, "providerModels is capped at 8: {stats}");
        let order: Vec<(&str, &str, &str)> = models
            .iter()
            .map(|row| {
                (
                    row["provider"].as_str().unwrap_or(""),
                    row["instanceId"].as_str().unwrap_or(""),
                    row["model"].as_str().unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            order,
            vec![
                ("codex", "codex", "z"),
                ("unknown", "weird", "unknown"),
                ("antigravity", "antigravity", "y"),
                ("codex", "codex", "a"),
                ("codex", "codex", "A"),
                ("codex", "codex", "B"),
                ("claudeAgent", "claudeAgent", "m1"),
                ("cursor", "cursor", "m2"),
            ],
            "{stats}"
        );
        let percents: Vec<f64> = models
            .iter()
            .map(|row| row["percent"].as_f64().unwrap_or(-1.0))
            .collect();
        assert_eq!(
            percents,
            vec![16.7, 16.7, 13.3, 10.0, 10.0, 10.0, 6.7, 6.7],
            "percents round to tenths over all merged rows: {stats}"
        );
        let unknown_row = models
            .iter()
            .find(|row| row["provider"] == "unknown")
            .expect("unrecognized provider row");
        assert_eq!(unknown_row["turnCount"], json!(5.0), "{stats}");
        assert_eq!(unknown_row["instanceId"], json!("weird"), "{stats}");
        assert_eq!(unknown_row["model"], json!("unknown"), "{stats}");
        assert!(
            models
                .iter()
                .all(|row| row["model"] != json!("m4") && row["model"] != json!("m5")),
            "ties beyond the cap are dropped: {stats}"
        );
        assert_eq!(stats["insights"]["topProvider"], json!("codex"), "{stats}");
        assert_eq!(
            stats["insights"]["topProviderPercent"],
            json!(64.0),
            "known-provider denominator excludes the unknown row: {stats}"
        );
        assert_eq!(stats["insights"]["topReasoning"], json!("high"), "{stats}");
        assert_eq!(
            stats["insights"]["topReasoningPercent"],
            json!(90.9),
            "reasoning denominator excludes unreasoned turns: {stats}"
        );
    }

    #[test]
    fn profile_stats_caps_skills_and_shapes_most_worked_project() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-skills-project");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            for index in 1..=14 {
                conn.execute(
                    "INSERT INTO profile_stats_deleted_skills \
                     (thread_id, name, kind, run_count) VALUES (?1, ?2, 'skill', ?3)",
                    params![
                        format!("skill-thread-{index:02}"),
                        format!("skill-{index:02}"),
                        index
                    ],
                )
                .unwrap();
            }
            insert_project_row(&conn, "project-gamma", "project", "  Gamma  ", "  /work/gamma  ");
            insert_project_row(&conn, "project-delta", "project", "Delta", "/work/delta");
            insert_project_row(&conn, "project-chat", "chat", "Chat", "/work/chat");
            insert_thread_in_project(&conn, "thread-gamma", "project-gamma");
            insert_thread_in_project(&conn, "thread-gamma-empty", "project-gamma");
            insert_thread_in_project(&conn, "thread-delta", "project-delta");
            insert_thread_in_project(&conn, "thread-chat", "project-chat");
            insert_user_message(&conn, "g1", "thread-gamma", "2026-06-01T09:00:00.000Z");
            insert_user_message(&conn, "g2", "thread-gamma", "2026-06-02T08:00:00.000Z");
            insert_user_message(&conn, "d1", "thread-delta", "2026-06-02T20:00:00.000Z");
            insert_user_message(&conn, "d2", "thread-delta", "2026-06-02T23:00:00.000Z");
            for index in 0..5 {
                insert_user_message(
                    &conn,
                    &format!("c{index}"),
                    "thread-chat",
                    "2026-06-02T12:00:00.000Z",
                );
            }
        }

        let stats = profile_stats();
        let skills = stats["skills"].as_array().expect("skills");
        assert_eq!(skills.len(), 12, "{stats}");
        assert_eq!(stats["insights"]["skillsExplored"], json!(14), "{stats}");
        assert_eq!(stats["insights"]["totalSkillsUsed"], json!(105.0), "{stats}");
        assert_eq!(
            skills[0],
            json!({
                "name": "skill-14",
                "displayName": "$skill-14",
                "kind": "skill",
                "runCount": 14,
            }),
            "{stats}"
        );
        assert_eq!(stats["mostUsedSkill"], skills[0], "{stats}");
        assert_eq!(
            stats["mostWorkedProject"],
            json!({
                "projectId": "project-gamma",
                "title": "Gamma",
                "workspaceRoot": "/work/gamma",
                "promptCount": 2.0,
                "threadCount": 1.0,
                "activeDays": 2.0,
                "lastWorkedAt": "2026-06-02T08:00:00.000Z",
            }),
            "active days outrank a later single-day project and chat projects never rank: {stats}"
        );

        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_row(&conn, "project-broken", "project", "", "/work/broken");
            insert_thread_in_project(&conn, "thread-broken", "project-broken");
            for index in 0..3 {
                insert_user_message(
                    &conn,
                    &format!("b{index}"),
                    "thread-broken",
                    "2026-06-02T10:00:00.000Z",
                );
            }
        }
        let stats = profile_stats();
        assert_eq!(
            stats["mostWorkedProject"],
            Value::Null,
            "an incomplete top project shapes to null instead of falling back: {stats}"
        );
    }

    #[test]
    fn profile_stats_excludes_automation_and_agent_prompt_origins_and_keeps_deleted_tombstones()
    {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-prompt-origins");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
            insert_thread_in_project(&conn, "thread-1", "project-1");
            insert_user_message(&conn, "m-null", "thread-1", "2026-06-01T09:00:00.000Z");
            insert_user_message(&conn, "m-user", "thread-1", "2026-06-01T10:00:00.000Z");
            insert_user_message(&conn, "m-auto", "thread-1", "2026-06-01T11:00:00.000Z");
            insert_user_message(&conn, "m-agent", "thread-1", "2026-06-01T12:00:00.000Z");
            conn.execute(
                "UPDATE projection_thread_messages SET dispatch_origin = 'user' \
                 WHERE message_id = 'm-user'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE projection_thread_messages SET dispatch_origin = 'automation' \
                 WHERE message_id = 'm-auto'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE projection_thread_messages SET dispatch_origin = 'agent' \
                 WHERE message_id = 'm-agent'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profile_stats_deleted_prompts (thread_id, project_id, created_at) \
                 VALUES ('purged-thread','project-1','2026-06-01T13:00:00.000Z')",
                [],
            )
            .unwrap();
        }

        let stats = profile_stats();
        assert_eq!(
            stats["activity"]["totalPromptsSent"],
            json!(3.0),
            "only NULL/user origin live prompts plus deleted tombstones count: {stats}"
        );
        assert_eq!(
            stats["mostWorkedProject"],
            json!({
                "projectId": "project-1",
                "title": "Project",
                "workspaceRoot": "/repo/project",
                "promptCount": 3.0,
                "threadCount": 2.0,
                "activeDays": 1.0,
                "lastWorkedAt": "2026-06-01T13:00:00.000Z",
            }),
            "{stats}"
        );
    }

    #[test]
    fn profile_stats_turn_insights_use_upstream_selection_and_session_precedence() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-turn-precedence");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
            insert_thread_in_project(&conn, "thread-ms", "project-1");
            conn.execute(
                "UPDATE projection_threads SET model_selection_json = ?1 \
                 WHERE thread_id = 'thread-ms'",
                [json!({
                    "provider": "codex",
                    "instanceId": "thread-inst",
                    "model": "thread-model",
                    "options": {"reasoningEffort": "medium"},
                })
                .to_string()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO projection_thread_sessions \
                 (thread_id, status, provider_name, provider_instance_id, updated_at) \
                 VALUES ('thread-ms','idle','session-name','session-inst','2026-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
            insert_user_message(&conn, "m-user", "thread-ms", "2026-01-01T00:00:00.000Z");
            insert_user_message(&conn, "m-auto", "thread-ms", "2026-01-01T00:00:00.000Z");
            conn.execute(
                "UPDATE projection_thread_messages SET dispatch_origin = 'user' \
                 WHERE message_id = 'm-user'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE projection_thread_messages SET dispatch_origin = 'automation' \
                 WHERE message_id = 'm-auto'",
                [],
            )
            .unwrap();
            insert_turn_start_payload(
                &conn,
                1,
                "stream-alias",
                json!({
                    "threadId": "thread-ms",
                    "turnId": "turn-a",
                    "messageId": "m-user",
                    "modelSelection": {
                        "provider": "claudeAgent",
                        "instanceId": "payload-inst",
                        "model": "payload-model",
                        "options": {"reasoningEffort": "high"},
                    },
                }),
            );
            insert_turn_start_payload(
                &conn,
                2,
                "stream-alias",
                json!({"threadId": "thread-ms", "turnId": "turn-b", "modelSelection": {}}),
            );
            insert_turn_start_payload(
                &conn,
                3,
                "stream-alias",
                json!({"threadId": "thread-ms", "turnId": "turn-c"}),
            );
            insert_turn_start_payload(
                &conn,
                4,
                "stream-alias",
                json!({"threadId": "thread-ms", "turnId": "turn-d"}),
            );
            insert_turn_start_payload(
                &conn,
                5,
                "stream-alias",
                json!({
                    "threadId": "thread-ms",
                    "turnId": "turn-auto",
                    "messageId": "m-auto",
                    "modelSelection": {"provider": "cursor", "model": "auto-model"},
                }),
            );
            insert_deleted_turn(
                &conn,
                "t-del",
                Some("cursor"),
                None,
                Some("deleted-model"),
                None,
                1,
            );
        }

        let stats = profile_stats();
        let models = stats["providerModels"].as_array().expect("provider models");
        let count_of = |provider: &str, instance: &str, model: &str| -> Option<f64> {
            models
                .iter()
                .find(|row| {
                    row["provider"] == provider
                        && row["instanceId"] == instance
                        && row["model"] == model
                })
                .and_then(|row| row["turnCount"].as_f64())
        };
        assert_eq!(
            count_of("claudeAgent", "payload-inst", "payload-model"),
            Some(1.0),
            "payload modelSelection wins and payload.threadId resolves the thread: {stats}"
        );
        assert_eq!(
            count_of("codex", "session-inst", "unknown"),
            Some(1.0),
            "empty payload modelSelection keeps thread provider but takes session instance \
             before thread instance, with no model fallback: {stats}"
        );
        assert_eq!(
            count_of("codex", "thread-inst", "thread-model"),
            Some(2.0),
            "missing modelSelection uses thread selection before session: {stats}"
        );
        assert_eq!(
            count_of("cursor", "cursor", "deleted-model"),
            Some(1.0),
            "deleted turn tombstones are preserved: {stats}"
        );
        assert!(
            models.iter().all(|row| row["model"] != "auto-model"),
            "automation-dispatched turn-start events are excluded: {stats}"
        );
        assert_eq!(stats["insights"]["topReasoning"], json!("medium"), "{stats}");
        assert_eq!(
            stats["insights"]["topReasoningPercent"],
            json!(66.7),
            "{stats}"
        );
    }

    #[test]
    fn profile_stats_extracts_canonical_array_reasoning_options() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-array-reasoning");
        {
            let conn = crate::orchestration_engine::open_state_rw().unwrap();
            insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
            insert_thread_in_project(&conn, "thread-array", "project-1");
            conn.execute(
                "UPDATE projection_threads SET model_selection_json = ?1 \
                 WHERE thread_id = 'thread-array'",
                [json!({
                    "provider": "codex",
                    "instanceId": "array-inst",
                    "model": "gpt-5",
                    "options": [
                        {"id": "effort", "value": "minimal"},
                        {"id": "reasoningEffort", "value": "xhigh"},
                    ],
                })
                .to_string()],
            )
            .unwrap();
            insert_turn_start_payload(
                &conn,
                1,
                "thread-array",
                json!({"threadId": "thread-array", "turnId": "turn-a"}),
            );
            insert_turn_start_payload(
                &conn,
                2,
                "thread-array",
                json!({
                    "threadId": "thread-array",
                    "turnId": "turn-b",
                    "modelSelection": {
                        "provider": "codex",
                        "instanceId": "array-inst",
                        "model": "gpt-5-array",
                        "options": [{"id": "reasoningEffort", "value": "high"}],
                    },
                }),
            );
            insert_turn_start_payload(
                &conn,
                3,
                "thread-array",
                json!({
                    "threadId": "thread-array",
                    "turnId": "turn-c",
                    "modelSelection": {
                        "provider": "codex",
                        "instanceId": "array-inst",
                        "model": "gpt-5",
                        "options": [
                            {"id": "reasoningEffort", "value": null},
                            {"id": "effort", "value": "low"},
                        ],
                    },
                }),
            );
            insert_turn_start_payload(
                &conn,
                4,
                "thread-array",
                json!({"threadId": "thread-array", "turnId": "turn-d"}),
            );
        }

        let stats = profile_stats();
        let models = stats["providerModels"].as_array().expect("provider models");
        let count_of = |provider: &str, instance: &str, model: &str| -> Option<f64> {
            models
                .iter()
                .find(|row| {
                    row["provider"] == provider
                        && row["instanceId"] == instance
                        && row["model"] == model
                })
                .and_then(|row| row["turnCount"].as_f64())
        };
        assert_eq!(count_of("codex", "array-inst", "gpt-5"), Some(3.0), "{stats}");
        assert_eq!(
            count_of("codex", "array-inst", "gpt-5-array"),
            Some(1.0),
            "{stats}"
        );
        assert_eq!(
            stats["insights"]["topReasoning"],
            json!("xhigh"),
            "array reasoningEffort outranks effort in both payload and thread options: {stats}"
        );
        assert_eq!(
            stats["insights"]["topReasoningPercent"],
            json!(66.7),
            "a null reasoningEffort entry blocks falling back to effort: {stats}"
        );
    }

    #[test]
    fn profile_stats_archive_snapshot_is_idempotent_and_clears_empty_tombstones() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-archive-snapshot");
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
        insert_thread_in_project(&conn, "thread-archive", "project-1");
        conn.execute(
            "UPDATE projection_threads SET deleted_at = '2026-06-14T10:10:00.000Z', \
             model_selection_json = ?1 WHERE thread_id = 'thread-archive'",
            [json!({
                "provider": "codex",
                "instanceId": "thread-inst",
                "model": "gpt-5",
                "options": {"reasoningEffort": "medium"},
            })
            .to_string()],
        )
        .unwrap();
        insert_user_message(&conn, "m1", "thread-archive", "2026-06-13T09:05:00.000Z");
        insert_user_message(&conn, "m2", "thread-archive", "2026-06-14T10:05:00.000Z");
        insert_user_message(&conn, "m-auto", "thread-archive", "2026-06-14T11:05:00.000Z");
        conn.execute(
            "UPDATE projection_thread_messages SET text = 'Use /check-code here', \
             skills_json = '[{\"name\":\"check-code\",\"path\":\"/skills/check-code/SKILL.md\"}]' \
             WHERE message_id = 'm1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE projection_thread_messages SET mentions_json = \
             '[{\"name\":\"reviewer\",\"path\":\"agent://reviewer\"}]' \
             WHERE message_id = 'm2'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE projection_thread_messages SET dispatch_origin = 'automation' \
             WHERE message_id = 'm-auto'",
            [],
        )
        .unwrap();
        insert_turn_start_payload(
            &conn,
            1,
            "thread-archive",
            json!({
                "threadId": "thread-archive",
                "turnId": "turn-1",
                "dispatchOrigin": "user",
                "modelSelection": {
                    "provider": "codex",
                    "instanceId": "work",
                    "model": "gpt-5-codex",
                    "options": [{"id": "reasoningEffort", "value": "high"}],
                },
            }),
        );
        insert_turn_start_payload(
            &conn,
            2,
            "thread-archive",
            json!({"threadId": "thread-archive", "turnId": "turn-2"}),
        );
        insert_turn_start_payload(
            &conn,
            3,
            "thread-archive",
            json!({
                "threadId": "thread-archive",
                "turnId": "turn-auto",
                "messageId": "m-auto",
                "modelSelection": {"provider": "cursor", "model": "auto-model"},
            }),
        );
        for (id, turn, seq, created_at, payload) in [
            (
                "a1",
                "turn-1",
                1,
                "2026-06-13T09:06:00.000Z",
                json!({"provider": "codex", "totalProcessedTokens": 3000}),
            ),
            (
                "a2",
                "turn-2",
                2,
                "2026-06-13T18:45:00.000Z",
                json!({"provider": "codex", "totalProcessedTokens": 5000}),
            ),
        ] {
            conn.execute(
                "INSERT INTO projection_thread_activities \
                 (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
                 VALUES (?1, 'thread-archive', ?2, 'info', 'context-window.updated', 'tokens', ?3, ?4, ?5)",
                params![id, turn, payload.to_string(), created_at, seq],
            )
            .unwrap();
        }

        assert!(snapshot_thread_profile_stats(&conn, "thread-archive").unwrap());

        let deleted_thread: (Option<String>, String) = conn
            .query_row(
                "SELECT project_id, deleted_at FROM profile_stats_deleted_threads \
                 WHERE thread_id = 'thread-archive'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            deleted_thread,
            (
                Some("project-1".to_string()),
                "2026-06-14T10:10:00.000Z".to_string()
            )
        );
        let prompt_times: Vec<String> = conn
            .prepare(
                "SELECT created_at FROM profile_stats_deleted_prompts \
                 WHERE thread_id = 'thread-archive' ORDER BY created_at",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            prompt_times,
            vec![
                "2026-06-13T09:05:00.000Z".to_string(),
                "2026-06-14T10:05:00.000Z".to_string(),
            ]
        );
        let turns: Vec<(String, String, String, String, i64)> = conn
            .prepare(
                "SELECT COALESCE(provider, ''), COALESCE(provider_instance_id, ''), \
                 COALESCE(model, ''), COALESCE(reasoning, ''), turn_count \
                 FROM profile_stats_deleted_turns WHERE thread_id = 'thread-archive' \
                 ORDER BY provider, provider_instance_id, model, reasoning",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            turns,
            vec![
                (
                    "codex".to_string(),
                    "thread-inst".to_string(),
                    "gpt-5".to_string(),
                    "medium".to_string(),
                    1,
                ),
                (
                    "codex".to_string(),
                    "work".to_string(),
                    "gpt-5-codex".to_string(),
                    "high".to_string(),
                    1,
                ),
            ]
        );
        let skills: Vec<(String, String, i64)> = conn
            .prepare(
                "SELECT name, kind, run_count FROM profile_stats_deleted_skills \
                 WHERE thread_id = 'thread-archive' ORDER BY kind, name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            skills,
            vec![
                ("reviewer".to_string(), "agent".to_string(), 1),
                ("check-code".to_string(), "skill".to_string(), 1),
            ]
        );
        let tokens: Vec<(String, String, Option<String>, String, i64, Option<i64>)> = conn
            .prepare(
                "SELECT created_at, provider, provider_instance_id, model, tokens, \
                 token_accounting_version FROM profile_stats_deleted_tokens \
                 WHERE thread_id = 'thread-archive' ORDER BY created_at",
            )
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            tokens,
            vec![
                (
                    "2026-06-13T09:06:00.000Z".to_string(),
                    "codex".to_string(),
                    Some("work".to_string()),
                    "gpt-5-codex".to_string(),
                    3000,
                    None,
                ),
                (
                    "2026-06-13T18:45:00.000Z".to_string(),
                    "codex".to_string(),
                    Some("thread-inst".to_string()),
                    "gpt-5".to_string(),
                    2000,
                    None,
                ),
            ]
        );

        // Re-running the snapshot replaces, never duplicates, per-thread rows.
        assert!(snapshot_thread_profile_stats(&conn, "thread-archive").unwrap());
        let counts: (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT \
                   (SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_prompts WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_turns WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_skills WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_tokens WHERE thread_id = ?1)",
                ["thread-archive"],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 2, 2, 2, 2));

        // Empty threads clear stale tombstones and write no new lifetime rows.
        insert_thread_in_project(&conn, "thread-empty", "project-1");
        conn.execute(
            "UPDATE projection_threads SET deleted_at = '2026-06-14T10:10:00.000Z' \
             WHERE thread_id = 'thread-empty'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO profile_stats_deleted_threads (thread_id, project_id, deleted_at) \
             VALUES ('thread-empty', 'project-1', '2026-06-14T10:10:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO profile_stats_deleted_tokens \
             (thread_id, created_at, provider, tokens) \
             VALUES ('thread-empty', '2026-06-14T10:10:00.000Z', 'codex', 100)",
            [],
        )
        .unwrap();
        assert!(snapshot_thread_profile_stats(&conn, "thread-empty").unwrap());
        let empty_counts: (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT \
                   (SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_prompts WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_turns WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_skills WHERE thread_id = ?1), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_tokens WHERE thread_id = ?1)",
                ["thread-empty"],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(empty_counts, (0, 0, 0, 0, 0));

        // A thread whose projection row is already gone leaves its tombstones intact.
        conn.execute(
            "INSERT INTO profile_stats_deleted_threads (thread_id, project_id, deleted_at) \
             VALUES ('thread-gone', 'project-1', '2026-06-14T10:10:00.000Z')",
            [],
        )
        .unwrap();
        assert!(!snapshot_thread_profile_stats(&conn, "thread-gone").unwrap());
        let gone: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = 'thread-gone'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gone, 1);
    }

    #[test]
    fn profile_stats_live_and_archived_merge_unchanged_after_purge() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-profile-archive-purge");
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
        insert_thread_in_project(&conn, "thread-keep", "project-1");
        insert_thread_in_project(&conn, "thread-purge", "project-1");
        insert_thread_in_project(&conn, "thread-retention", "project-1");
        insert_user_message(&conn, "keep-m1", "thread-keep", "2026-06-13T08:05:00.000Z");
        insert_user_message(&conn, "purge-m1", "thread-purge", "2026-06-13T09:05:00.000Z");
        insert_user_message(&conn, "purge-m2", "thread-purge", "2026-06-14T10:05:00.000Z");
        insert_user_message(
            &conn,
            "retention-m1",
            "thread-retention",
            "2026-06-08T09:05:00.000Z",
        );
        conn.execute(
            "UPDATE projection_thread_messages SET text = 'Use /check-code here', \
             skills_json = '[{\"name\":\"check-code\",\"path\":\"/skills/check-code/SKILL.md\"}]' \
             WHERE message_id = 'purge-m1'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE projection_thread_messages SET mentions_json = \
             '[{\"name\":\"reviewer\",\"path\":\"agent://reviewer\"}]' \
             WHERE message_id = 'purge-m2'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE projection_threads SET deleted_at = '2020-01-01T00:00:00.000Z' \
             WHERE thread_id IN ('thread-purge', 'thread-retention')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, actor_kind, payload_json, metadata_json) \
             VALUES ('delete-purge', 'thread', 'thread-purge', 100, 'thread.deleted', \
              '2020-01-01T00:00:00.000Z', 'manual-delete:test', 'user', \
              '{\"threadId\":\"thread-purge\",\"deletedAt\":\"2020-01-01T00:00:00.000Z\"}', '{}'), \
              ('delete-retention', 'thread', 'thread-retention', 1, 'thread.deleted', \
              '2020-01-01T00:00:00.000Z', 'thread-retention:legacy', 'system', \
              '{\"threadId\":\"thread-retention\",\"deletedAt\":\"2020-01-01T00:00:00.000Z\"}', '{}')",
            [],
        )
        .unwrap();
        insert_turn_start_payload(
            &conn,
            1,
            "thread-purge",
            json!({
                "threadId": "thread-purge",
                "turnId": "turn-1",
                "dispatchOrigin": "user",
                "modelSelection": {
                    "provider": "codex",
                    "instanceId": "work",
                    "model": "gpt-5-codex",
                    "options": [{"id": "reasoningEffort", "value": "high"}],
                },
            }),
        );
        insert_turn_start_payload(
            &conn,
            2,
            "thread-purge",
            json!({
                "threadId": "thread-purge",
                "turnId": "turn-claude",
                "dispatchOrigin": "user",
                "modelSelection": {
                    "provider": "claudeAgent",
                    "instanceId": "claudeAgent",
                    "model": "claude-sonnet",
                    "options": {"reasoningEffort": "high"},
                },
            }),
        );
        for (id, seq, created_at, total) in [
            ("purge-c1", 1, "2026-06-13T09:06:00.000Z", 3000),
            ("purge-c2", 2, "2026-06-13T18:45:00.000Z", 5000),
        ] {
            conn.execute(
                "INSERT INTO projection_thread_activities \
                 (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
                 VALUES (?1, 'thread-purge', 'turn-1', 'info', 'context-window.updated', 'tokens', ?2, ?3, ?4)",
                params![
                    id,
                    json!({"provider": "codex", "totalProcessedTokens": total}).to_string(),
                    created_at,
                    seq,
                ],
            )
            .unwrap();
        }
        insert_completed(
            &conn,
            3,
            "thread-purge",
            "turn-claude",
            "2026-06-13T19:00:00.000Z",
            claude_usage_payload(400),
        );

        let stats_before = profile_stats();
        let token_before = profile_token_stats();
        let stats_before_ist =
            get_profile_stats(&json!({"utcOffsetMinutes": 330})).expect("profile stats IST");
        let token_before_ist = get_profile_token_stats(&json!({"utcOffsetMinutes": 330}))
            .expect("profile token stats IST");
        ack_all_provider_events(&conn);

        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);

        let remaining: Vec<String> = conn
            .prepare("SELECT thread_id FROM projection_threads ORDER BY thread_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            remaining,
            vec!["thread-keep".to_string(), "thread-retention".to_string()],
            "only the manual delete is purged; retention-hidden rows stay live"
        );
        let archived_claude: Vec<(i64, Option<i64>)> = conn
            .prepare(
                "SELECT tokens, token_accounting_version FROM profile_stats_deleted_tokens \
                 WHERE thread_id = 'thread-purge' AND provider = 'claudeAgent'",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(archived_claude, vec![(400, Some(1))]);
        let tombstone_counts: (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT \
                   (SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_prompts WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_turns WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_skills WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_tokens WHERE thread_id = 'thread-purge')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(tombstone_counts, (1, 2, 2, 2, 3));

        let stats_after = profile_stats();
        for field in [
            "activity",
            "activeHours",
            "insights",
            "providerModels",
            "skills",
            "mostUsedSkill",
            "mostWorkedProject",
        ] {
            assert_eq!(
                stats_after[field], stats_before[field],
                "profile stats {field} changed across archive purge: {stats_after}"
            );
        }
        assert_eq!(profile_token_stats(), token_before);
        assert_eq!(
            get_profile_token_stats(&json!({"utcOffsetMinutes": 330})).unwrap(),
            token_before_ist
        );
        let stats_after_ist = get_profile_stats(&json!({"utcOffsetMinutes": 330})).unwrap();
        assert_eq!(stats_after_ist["activity"], stats_before_ist["activity"]);
        assert_eq!(stats_after_ist["activeHours"], stats_before_ist["activeHours"]);

        // Replaying the sweep after the projection row is gone is a no-op.
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 0);
        assert_eq!(profile_token_stats(), token_before);
    }

    #[test]
    fn purge_defers_for_unresolved_deliveries_and_queued_promotions() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-purge-fence-durable");
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");

        insert_thread_in_project(&conn, "thread-delivery", "project-1");
        insert_user_message(&conn, "delivery-m1", "thread-delivery", "2026-06-13T09:05:00.000Z");
        mark_thread_deleted_manual(&conn, "thread-delivery");
        ack_all_provider_events(&conn);
        conn.execute(
            "INSERT INTO orchestration_event_deliveries \
             (consumer_name, event_sequence, thread_id, state, updated_at) \
             VALUES ('provider-command-reactor.v1', 9001, 'thread-delivery', 'dead', \
                     '2020-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        // Existing tombstones must stay untouched while the purge is deferred.
        conn.execute(
            "INSERT INTO profile_stats_deleted_threads (thread_id, project_id, deleted_at) \
             VALUES ('thread-delivery', 'project-1', '2019-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO profile_stats_deleted_tokens \
             (thread_id, created_at, provider, tokens) \
             VALUES ('thread-delivery', '2019-01-01T00:00:00.000Z', 'codex', 777)",
            [],
        )
        .unwrap();

        for state in ["inflight", "retry", "dead", "uncertain"] {
            conn.execute(
                "UPDATE orchestration_event_deliveries SET state = ?1 \
                 WHERE consumer_name = 'provider-command-reactor.v1' AND event_sequence = 9001",
                [state],
            )
            .unwrap();
            assert_eq!(
                crate::orchestration_engine::purge_deleted_threads(),
                0,
                "delivery state {state} must fence the purge"
            );
            let thread_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-delivery'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(thread_count, 1);
            let sentinel: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM profile_stats_deleted_tokens \
                     WHERE thread_id = 'thread-delivery' AND tokens = 777",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(sentinel, 1, "deferred purge must not clear tombstones");
        }
        conn.execute(
            "UPDATE orchestration_event_deliveries SET state = 'succeeded' \
             WHERE consumer_name = 'provider-command-reactor.v1' AND event_sequence = 9001",
            [],
        )
        .unwrap();
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);
        let delivery_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_event_deliveries WHERE thread_id = 'thread-delivery'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(delivery_rows, 0, "settled deliveries are removed with the thread");
        let sentinel_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM profile_stats_deleted_tokens \
                 WHERE thread_id = 'thread-delivery' AND tokens = 777",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sentinel_after, 0, "committed purge refreshes the snapshot");

        insert_thread_in_project(&conn, "thread-queued", "project-1");
        insert_user_message(&conn, "queued-m1", "thread-queued", "2026-06-13T09:05:00.000Z");
        mark_thread_deleted_manual(&conn, "thread-queued");
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, actor_kind, payload_json, metadata_json) \
             VALUES ('queued-event', 'thread', 'thread-queued', 2001, 'thread.turn-queued', \
                     '2026-01-01T00:00:00.000Z', 'cmd-queued', 'user', \
                     '{\"threadId\":\"thread-queued\"}', '{}')",
            [],
        )
        .unwrap();
        let queued_seq: i64 = conn
            .query_row(
                "SELECT sequence FROM orchestration_events WHERE event_id = 'queued-event'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        ack_all_provider_events(&conn);
        for state in ["queued", "promoting"] {
            conn.execute(
                "INSERT OR REPLACE INTO queued_turn_promotions \
                 (queued_event_sequence, thread_id, message_id, dispatch_mode, state, \
                  created_at, updated_at) \
                 VALUES (?2, 'thread-queued', 'queued-m1', 'queue', ?1, \
                         '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
                params![state, queued_seq],
            )
            .unwrap();
            assert_eq!(
                crate::orchestration_engine::purge_deleted_threads(),
                0,
                "queued promotion state {state} must fence the purge"
            );
            let thread_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-queued'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(thread_count, 1);
        }
        conn.execute(
            "UPDATE queued_turn_promotions SET state = 'promoted' \
             WHERE queued_event_sequence = ?1",
            [queued_seq],
        )
        .unwrap();
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);
        let promotion_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM queued_turn_promotions WHERE thread_id = 'thread-queued'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(promotion_rows, 0);
    }

    #[test]
    fn purge_defers_only_for_unconsumed_provider_intent_events() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-purge-fence-events");
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");

        insert_thread_in_project(&conn, "thread-intent", "project-1");
        insert_user_message(&conn, "intent-m1", "thread-intent", "2026-06-13T09:05:00.000Z");
        mark_thread_deleted_manual(&conn, "thread-intent");
        ack_all_provider_events(&conn);
        // Payload threadId matches even when stream_id differs.
        insert_turn_start_payload(
            &conn,
            2001,
            "other-stream",
            json!({"threadId": "thread-intent", "turnId": "turn-late"}),
        );
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 0);
        let thread_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-intent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(thread_count, 1);
        ack_all_provider_events(&conn);
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);

        // A non-provider-intent event left unconsumed does not fence the purge.
        insert_thread_in_project(&conn, "thread-nonintent", "project-1");
        insert_user_message(&conn, "nonintent-m1", "thread-nonintent", "2026-06-13T09:05:00.000Z");
        mark_thread_deleted_manual(&conn, "thread-nonintent");
        ack_all_provider_events(&conn);
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, actor_kind, payload_json, metadata_json) \
             VALUES ('nonintent-event', 'thread', 'thread-nonintent', 2002, \
                     'thread.activity-appended', '2026-01-01T00:00:00.000Z', 'cmd-ni', 'system', \
                     '{\"threadId\":\"thread-nonintent\"}', '{}')",
            [],
        )
        .unwrap();
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-nonintent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn purge_removes_all_thread_rows_and_preserves_archives_and_other_threads() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-purge-atomic-cleanup");
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
        insert_thread_in_project(&conn, "thread-purge", "project-1");
        insert_thread_in_project(&conn, "thread-keep", "project-1");
        insert_user_message(&conn, "keep-m1", "thread-keep", "2026-06-13T09:05:00.000Z");
        insert_user_message(&conn, "purge-m1", "thread-purge", "2026-06-13T09:05:00.000Z");
        insert_user_message(&conn, "purge-m-auto", "thread-purge", "2026-06-13T09:04:00.000Z");
        conn.execute(
            "UPDATE projection_thread_messages SET dispatch_origin = 'automation' \
             WHERE message_id = 'purge-m-auto'",
            [],
        )
        .unwrap();
        insert_turn_start_payload(
            &conn,
            1,
            "thread-purge",
            json!({
                "threadId": "thread-purge",
                "turnId": "turn-1",
                "dispatchOrigin": "automation",
                "modelSelection": {"provider": "codex", "instanceId": "codex", "model": "gpt-5"},
            }),
        );
        conn.execute(
            "INSERT INTO projection_thread_activities \
             (activity_id, thread_id, turn_id, tone, kind, summary, payload_json, created_at, sequence) \
             VALUES ('a-bg', 'thread-purge', 'turn-1', 'info', 'context-window.updated', 'tokens', ?1, \
                     '2026-06-13T09:06:00.000Z', 1)",
            [json!({"provider": "codex", "totalProcessedTokens": 100}).to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_turns \
             (thread_id, turn_id, pending_message_id, state, requested_at, started_at, \
              completed_at, checkpoint_turn_count, checkpoint_ref, checkpoint_status, \
              checkpoint_files_json) \
             VALUES ('thread-purge', 'turn-1', 'purge-m-auto', 'completed', \
                     '2026-06-13T09:05:00.000Z', '2026-06-13T09:05:01.000Z', \
                     '2026-06-13T09:06:01.000Z', 1, \
                     'refs/synara/checkpoints/otherthread/turn/1', 'ready', '[]')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_sessions (thread_id, status, updated_at) \
             VALUES ('thread-purge', 'stopped', '2026-06-13T09:07:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_pending_interactions \
             (interaction_kind, request_id, thread_id, status, created_at) \
             VALUES ('approval', 'req-1', 'thread-purge', 'pending', '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO provider_session_runtime \
             (thread_id, provider_name, adapter_key, status, last_seen_at) \
             VALUES ('thread-purge', 'codex', 'codex', 'stopped', '2026-06-13T09:07:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_import_history (thread_id, revision, state_json) \
             VALUES ('thread-purge', 1, '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_text_segments \
             (thread_id, message_id, sequence, started_at, ended_at, text) \
             VALUES ('thread-purge', 'purge-m1', 1, '2026-06-13T09:05:00.000Z', \
                     '2026-06-13T09:05:01.000Z', 'hello')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_text_chunks \
             (thread_id, message_id, event_sequence, text_json, updated_at) \
             VALUES ('thread-purge', 'purge-m1', 1, '{}', '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_thread_proposed_plans \
             (plan_id, thread_id, plan_markdown, created_at, updated_at) \
             VALUES ('plan-1', 'thread-purge', 'plan', '2026-06-13T09:05:00.000Z', \
                     '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO checkpoint_diff_blobs \
             (thread_id, from_turn_count, to_turn_count, diff, created_at) \
             VALUES ('thread-purge', 0, 1, 'diff', '2026-06-13T09:06:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO profile_stats_claude_legacy_usage (thread_id, turn_id, tokens) \
             VALUES ('thread-purge', 'legacy', 10)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO provider_runtime_events \
             (event_id, thread_id, event_type, event_json, persisted_at) \
             VALUES ('pre-1', 'thread-purge', 'raw', '{}', '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO provider_runtime_open_turns \
             (thread_id, turn_id, first_sequence, updated_at) \
             VALUES ('thread-purge', 'turn-1', 1, '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO external_mcp_integrations \
             (integration_id, name, audience, client_kind, capabilities_json, created_at, \
              expires_at, rate_limit_per_minute, concurrency_limit) \
             VALUES ('integ-1', 'Test integration', 'synara.external-mcp', 'other', '{}', \
                     '2026-06-13T09:05:00.000Z', '2027-06-13T09:05:00.000Z', 60, 10)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO external_mcp_operations \
             (operation_id, integration_id, request_id, fingerprint, requested_count, plan_json, \
              status, created_at, updated_at) \
             VALUES ('mcp-op-1', 'integ-1', 'mcp-req-1', 'mcp-fp-1', 1, '[]', 'completed', \
                     '2026-06-13T09:05:00.000Z', '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO external_mcp_tasks \
             (integration_id, operation_id, request_id, thread_id, project_id, status, \
              created_at, updated_at) \
             VALUES ('integ-1', 'mcp-op-1', 'mcp-req-1', 'thread-purge', 'project-1', 'planned', \
                     '2026-06-13T09:05:00.000Z', '2026-06-13T09:05:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_definitions \
             (automation_id, project_id, name, prompt, schedule_json, enabled, \
              model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
              stop_on_error, minimum_interval_seconds, retry_policy_json, misfire_policy, \
              acknowledged_risks_json, iteration_count, created_at, updated_at) \
             VALUES ('auto-1', 'project-1', 'Automation', 'prompt', '{}', 1, '{}', \
                     'full-access', 'default', 'auto', 'heartbeat', 0, 60, '{}', 'run-once', \
                     '[]', 0, '2026-06-13T09:00:00.000Z', '2026-06-13T09:00:00.000Z')",
            [],
        )
        .unwrap();
        for (op_id, turn_id, status, plan) in [
            ("op-reserved", "turn-res", "reserved", "[]"),
            ("op-completed", "turn-comp", "completed", "[]"),
            ("op-failed", "turn-fail", "failed", "[]"),
        ] {
            conn.execute(
                "INSERT INTO agent_gateway_operations \
                 (operation_id, caller_thread_id, caller_turn_id, operation_kind, request_id, \
                  fingerprint, requested_count, plan_json, status, created_at, updated_at) \
                 VALUES (?1, 'thread-purge', ?2, 'create_threads', ?1, ?1, 1, ?3, ?4, \
                         '2026-06-13T09:05:00.000Z', '2026-06-13T09:05:00.000Z')",
                params![op_id, turn_id, plan, status],
            )
            .unwrap();
        }
        let live_plan = json!([
            {
                "workspaceRoot": "/secret/local",
                "environment": "local",
                "worktreeRef": null,
                "newBranch": null,
                "plannedWorktreePath": null,
                "ownershipPreflightPassed": true,
                "ids": {"threadId": "child-1", "compensateCommandId": "comp-1"}
            },
            {
                "workspaceRoot": "/repo",
                "environment": "worktree",
                "worktreeRef": "origin/main",
                "newBranch": "synara/x",
                "plannedWorktreePath": "/wt/x",
                "ownershipPreflightPassed": true,
                "worktreeOwnership": {
                    "operationId": "op-live",
                    "path": "/wt/x",
                    "branch": "synara/x",
                    "token": "tok",
                    "gitDir": "/repo/.git/worktrees/x",
                    "head": "abc123",
                    "recordedAt": "2026-06-13T09:05:00.000Z"
                },
                "ids": {"threadId": "child-2", "compensateCommandId": "comp-2"}
            }
        ])
        .to_string();
        conn.execute(
            "INSERT INTO agent_gateway_operations \
             (operation_id, caller_thread_id, caller_turn_id, operation_kind, request_id, \
              fingerprint, requested_count, plan_json, status, created_at, updated_at) \
             VALUES ('op-live', 'thread-purge', 'turn-live', 'create_threads', 'op-live', \
                     'op-live', 2, ?1, 'dispatching', '2026-06-13T09:05:00.000Z', \
                     '2026-06-13T09:05:00.000Z')",
            [live_plan],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_runs \
             (run_id, automation_id, project_id, thread_id, trigger_type, status, scheduled_for, \
              claimed_by, lease_expires_at, permission_snapshot_json, created_at, updated_at) \
             VALUES ('run-1', 'auto-1', 'project-1', 'thread-purge', 'scheduled', 'running', \
                     '2026-06-13T09:00:00.000Z', 'worker-1', '2027-01-01T00:00:00.000Z', '{}', \
                     '2026-06-13T09:00:00.000Z', '2026-06-13T09:00:00.000Z'), \
                    ('run-done', 'auto-1', 'project-1', 'thread-purge', 'scheduled', 'succeeded', \
                     '2026-06-13T08:00:00.000Z', NULL, NULL, '{}', \
                     '2026-06-13T08:00:00.000Z', '2026-06-13T08:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_event_deliveries \
             (consumer_name, event_sequence, thread_id, state, updated_at) \
             VALUES ('provider-command-reactor.v1', 9100, 'thread-purge', 'succeeded', \
                     '2020-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, actor_kind, payload_json, metadata_json) \
             VALUES ('promoted-event', 'thread', 'thread-purge', 1002, 'thread.turn-queued', \
                     '2026-01-01T00:00:00.000Z', 'cmd-promoted', 'user', \
                     '{\"threadId\":\"thread-purge\"}', '{}')",
            [],
        )
        .unwrap();
        let promoted_seq: i64 = conn
            .query_row(
                "SELECT sequence FROM orchestration_events WHERE event_id = 'promoted-event'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO queued_turn_promotions \
             (queued_event_sequence, thread_id, message_id, dispatch_mode, state, \
              created_at, updated_at) \
             VALUES (?1, 'thread-purge', 'purge-m1', 'queue', 'promoted', \
                     '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
            [promoted_seq],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO usage_analytics_deleted_tokens \
             (thread_id, project_id, created_at, dispatch_origin, provider, model, tokens) \
             VALUES ('thread-purge', 'project-1', '2020-01-01T00:00:00.000Z', 'automation', \
                     'stale', 'stale', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO orchestration_events \
             (event_id, aggregate_kind, stream_id, stream_version, event_type, occurred_at, \
              command_id, actor_kind, payload_json, metadata_json) \
             VALUES ('related-event', 'thread', 'other-stream', 1001, 'thread.meta-updated', \
                     '2026-01-01T00:00:00.000Z', 'cmd-rel', 'user', \
                     '{\"threadId\":\"thread-purge\"}', '{}')",
            [],
        )
        .unwrap();
        mark_thread_deleted_manual(&conn, "thread-purge");
        ack_all_provider_events(&conn);

        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);

        let count = |table: &str| -> i64 {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE thread_id = 'thread-purge'"),
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        for table in [
            "projection_thread_messages",
            "projection_thread_activities",
            "projection_turns",
            "projection_thread_sessions",
            "projection_pending_interactions",
            "provider_session_runtime",
            "project_import_history",
            "message_text_segments",
            "message_text_chunks",
            "projection_thread_proposed_plans",
            "checkpoint_diff_blobs",
            "profile_stats_claude_legacy_usage",
            "provider_runtime_events",
            "provider_runtime_open_turns",
            "orchestration_event_deliveries",
            "queued_turn_promotions",
        ] {
            assert_eq!(count(table), 0, "{table} rows must be purged");
        }
        let thread_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-purge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(thread_rows, 0);
        let events_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events WHERE aggregate_kind = 'thread' \
                 AND (stream_id = 'thread-purge' OR \
                      (CASE WHEN json_valid(payload_json) \
                            THEN json_extract(payload_json, '$.threadId') END) = 'thread-purge')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(events_left, 0);

        let mcp_status: String = conn
            .query_row(
                "SELECT status FROM external_mcp_tasks WHERE thread_id = 'thread-purge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mcp_status, "failed");

        let gateway_ops: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM agent_gateway_operations \
                 WHERE caller_thread_id = 'thread-purge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gateway_ops, 0);
        let (live_caller, live_turn, live_req, live_fp, purged_at, plan_json): (
            String,
            String,
            String,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT caller_thread_id, caller_turn_id, request_id, fingerprint, \
                        caller_purged_at, plan_json \
                 FROM agent_gateway_operations WHERE operation_id = 'op-live'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(live_caller, "purged-thread:op-live");
        assert_eq!(live_turn, "purged-turn:op-live");
        assert_eq!(live_req, "op-live");
        assert_eq!(live_fp, "op-live");
        assert_eq!(purged_at.as_deref(), Some("2020-01-01T00:00:00.000Z"));
        let plan: Value = serde_json::from_str(&plan_json).unwrap();
        assert_eq!(plan[0]["workspaceRoot"], json!(""));
        assert_eq!(plan[0]["environment"], json!("local"));
        assert_eq!(plan[0]["ids"]["threadId"], json!("child-1"));
        assert_eq!(plan[1]["workspaceRoot"], json!("/repo"));
        assert_eq!(plan[1]["worktreeRef"], json!("origin/main"));
        assert_eq!(plan[1]["worktreeOwnership"]["path"], json!("/wt/x"));
        assert_eq!(plan[1]["worktreeOwnership"]["head"], json!("abc123"));

        let (run_status, run_error, run_result, run_claimed, run_lease, run_finished, run_updated): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "SELECT status, error, result_json, claimed_by, lease_expires_at, finished_at, \
                        updated_at FROM automation_runs WHERE run_id = 'run-1'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(run_status, "interrupted");
        assert_eq!(
            run_error.as_deref(),
            Some("Automation run was interrupted because its thread was deleted.")
        );
        let result: Value = serde_json::from_str(run_result.as_deref().unwrap()).unwrap();
        assert_eq!(
            result,
            json!({
                "outcome": "needs-attention",
                "summary": "Automation run was interrupted because its thread was deleted.",
                "severity": "warning",
                "unread": true,
                "archivedAt": null,
            })
        );
        assert_eq!(run_claimed, None);
        assert_eq!(run_lease, None);
        assert_eq!(run_finished.as_deref(), Some("2020-01-01T00:00:00.000Z"));
        assert_eq!(run_updated, "2020-01-01T00:00:00.000Z");
        let done_status: String = conn
            .query_row("SELECT status FROM automation_runs WHERE run_id = 'run-done'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(done_status, "succeeded");

        let analytics: Vec<(String, String, String, i64)> = conn
            .prepare(
                "SELECT dispatch_origin, provider, model, tokens FROM usage_analytics_deleted_tokens \
                 WHERE thread_id = 'thread-purge' ORDER BY created_at",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            analytics,
            vec![("automation".to_string(), "codex".to_string(), "gpt-5".to_string(), 100)]
        );

        let tombstones: (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT \
                   (SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_prompts WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_turns WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_skills WHERE thread_id = 'thread-purge'), \
                   (SELECT COUNT(*) FROM profile_stats_deleted_tokens WHERE thread_id = 'thread-purge')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(tombstones, (1, 1, 1, 0, 0), "archived profile stats are preserved");

        let keep_threads: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-keep'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let keep_messages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_thread_messages WHERE thread_id = 'thread-keep'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((keep_threads, keep_messages), (1, 1));

        // Replay is a no-op and leaves analytics/tombstones intact.
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 0);
        let analytics_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM usage_analytics_deleted_tokens WHERE thread_id = 'thread-purge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(analytics_count, 1);
        let tombstone_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = 'thread-purge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstone_after, 1);
    }

    #[test]
    fn purge_failure_rolls_back_every_write_and_can_replay() {
        let _env_guard = crate::subagent_threads::INTEGRATION_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _home = HomeGuard::new("synara-purge-rollback");
        let conn = crate::orchestration_engine::open_state_rw().unwrap();
        insert_project_row(&conn, "project-1", "project", "Project", "/repo/project");
        insert_thread_in_project(&conn, "thread-fail", "project-1");
        insert_user_message(&conn, "fail-m1", "thread-fail", "2026-06-13T09:05:00.000Z");
        mark_thread_deleted_manual(&conn, "thread-fail");
        ack_all_provider_events(&conn);
        conn.execute(
            "INSERT INTO orchestration_event_deliveries \
             (consumer_name, event_sequence, thread_id, state, updated_at) \
             VALUES ('provider-command-reactor.v1', 9200, 'thread-fail', 'succeeded', \
                     '2020-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_gateway_operations \
             (operation_id, caller_thread_id, caller_turn_id, operation_kind, request_id, \
              fingerprint, requested_count, plan_json, status, created_at, updated_at) \
             VALUES ('op-bad', 'thread-fail', 'turn-fail', 'create_threads', 'op-bad', \
                     'op-bad', 1, 'not-json', 'dispatching', '2020-01-01T00:00:00.000Z', \
                     '2020-01-01T00:00:00.000Z')",
            [],
        )
        .unwrap();

        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 0);

        let thread_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let message_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_thread_messages WHERE thread_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let delivery_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_event_deliveries WHERE thread_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let event_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events WHERE stream_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let tombstone_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (op_caller, op_plan): (String, String) = conn
            .query_row(
                "SELECT caller_thread_id, plan_json FROM agent_gateway_operations \
                 WHERE operation_id = 'op-bad'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(thread_count, 1, "failed purge must not delete the thread");
        assert_eq!(message_count, 1, "failed purge must not delete messages");
        assert_eq!(delivery_count, 1, "failed purge must not delete deliveries");
        assert_eq!(event_count, 1, "failed purge must not delete events");
        assert_eq!(tombstone_count, 0, "failed purge must roll back the snapshot");
        assert_eq!(op_caller, "thread-fail");
        assert_eq!(op_plan, "not-json");

        conn.execute(
            "UPDATE agent_gateway_operations SET plan_json = '[]' WHERE operation_id = 'op-bad'",
            [],
        )
        .unwrap();
        assert_eq!(crate::orchestration_engine::purge_deleted_threads(), 1);
        let thread_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM projection_threads WHERE thread_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(thread_after, 0);
        let tombstone_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM profile_stats_deleted_threads WHERE thread_id = 'thread-fail'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstone_after, 1);
    }
}

#[cfg(test)]
mod identity_tests {
    use super::{derive_initials, sanitize_handle};

    #[test]
    fn handle_matches_ts_server() {
        assert_eq!(sanitize_handle("sandbox-home"), "@sandboxhome");
        assert_eq!(sanitize_handle("Jane.Doe_2"), "@janedoe_2");
        assert_eq!(sanitize_handle("---"), "@synara");
    }

    #[test]
    fn initials_match_ts_server() {
        assert_eq!(derive_initials("sandbox-home"), "SH");
        assert_eq!(derive_initials("alex"), "AL");
        assert_eq!(derive_initials("jane.doe"), "JD");
        assert_eq!(derive_initials("x"), "X");
        assert_eq!(derive_initials("--"), "--");
    }
}
