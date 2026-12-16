//! projectAgent.* read methods against the state db copy.
//! Ported from apps/server/src/projectAgent/Layers/ProjectAgentService.ts +
//! persistence/Layers/ProjectAgentRepository.ts (Synara impl; contracts only
//! set the wire shapes). Write/runtime methods stay relayed.
use crate::orchestration_snapshot::open_state_copy;
use crate::todo::{WsErr, state_dir};
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, Copy)]
enum KeyedLibraryLockKind {
    RootResolution,
    RootContents,
    Project,
}

struct KeyedLibraryLockEntry {
    state: Mutex<KeyedLibraryLockState>,
    available: Condvar,
    users: AtomicUsize,
}

struct KeyedLibraryLockState {
    next_ticket: u64,
    serving: u64,
}

struct KeyedLibraryLockPermit {
    kind: KeyedLibraryLockKind,
    key: String,
    entry: Arc<KeyedLibraryLockEntry>,
    ticket: u64,
}

impl Drop for KeyedLibraryLockPermit {
    fn drop(&mut self) {
        {
            let mut state = lock_recover(&self.entry.state);
            state.serving = state.serving.max(self.ticket + 1);
            self.entry.available.notify_all();
        }
        let mut locks = lock_recover(keyed_library_locks(self.kind));
        let remaining_users = self
            .entry
            .users
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining_users == 0
            && locks
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.entry))
        {
            locks.remove(&self.key);
        }
    }
}

fn keyed_library_locks(
    kind: KeyedLibraryLockKind,
) -> &'static Mutex<HashMap<String, Arc<KeyedLibraryLockEntry>>> {
    static ROOT_RESOLUTION: OnceLock<Mutex<HashMap<String, Arc<KeyedLibraryLockEntry>>>> =
        OnceLock::new();
    static ROOT_CONTENTS: OnceLock<Mutex<HashMap<String, Arc<KeyedLibraryLockEntry>>>> =
        OnceLock::new();
    static PROJECTS: OnceLock<Mutex<HashMap<String, Arc<KeyedLibraryLockEntry>>>> =
        OnceLock::new();
    match kind {
        KeyedLibraryLockKind::RootResolution => {
            ROOT_RESOLUTION.get_or_init(|| Mutex::new(HashMap::new()))
        }
        KeyedLibraryLockKind::RootContents => ROOT_CONTENTS.get_or_init(|| Mutex::new(HashMap::new())),
        KeyedLibraryLockKind::Project => PROJECTS.get_or_init(|| Mutex::new(HashMap::new())),
    }
}

fn acquire_keyed_library_lock(
    kind: KeyedLibraryLockKind,
    key: String,
) -> KeyedLibraryLockPermit {
    let entry = {
        let mut locks = lock_recover(keyed_library_locks(kind));
        let entry = locks.entry(key.clone()).or_insert_with(|| {
            Arc::new(KeyedLibraryLockEntry {
                state: Mutex::new(KeyedLibraryLockState {
                    next_ticket: 0,
                    serving: 0,
                }),
                available: Condvar::new(),
                users: AtomicUsize::new(0),
            })
        });
        entry.users.fetch_add(1, Ordering::SeqCst);
        Arc::clone(entry)
    };
    let ticket = {
        let mut state = lock_recover(&entry.state);
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        while ticket != state.serving {
            state = entry
                .available
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        ticket
    };
    KeyedLibraryLockPermit {
        kind,
        key,
        entry,
        ticket,
    }
}

fn acquire_library_root_lock(project_id: &str) -> KeyedLibraryLockPermit {
    acquire_keyed_library_lock(
        KeyedLibraryLockKind::RootResolution,
        project_id.to_string(),
    )
}

fn acquire_project_lock(project_id: &str) -> KeyedLibraryLockPermit {
    acquire_keyed_library_lock(KeyedLibraryLockKind::Project, project_id.to_string())
}

fn canonical_library_lock_key(root: &Path) -> String {
    let canonical = canonicalize_library_location(root);
    let text = canonical.to_string_lossy().to_string();
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text
    }
}

fn acquire_library_queue_lock(root: &Path) -> KeyedLibraryLockPermit {
    acquire_keyed_library_lock(
        KeyedLibraryLockKind::RootContents,
        canonical_library_lock_key(root),
    )
}

fn acquire_library_queue_locks(roots: &[&Path]) -> Vec<KeyedLibraryLockPermit> {
    let mut keys: Vec<String> = roots
        .iter()
        .map(|root| canonical_library_lock_key(root))
        .collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|key| acquire_keyed_library_lock(KeyedLibraryLockKind::RootContents, key))
        .collect()
}

fn provider_display_name(provider: &str) -> &str {
    match provider {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "devin" => "Devin",
        "antigravity" => "Antigravity",
        "grok" => "Grok",
        "droid" => "Droid",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "omp" => "Oh My Pi",
        other => other,
    }
}

fn upstream_provider_unavailable_message(status: Option<&Value>, display: &str) -> Option<String> {
    let status = status?;
    if status.get("available").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    Some(
        status
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("{display} is not installed or not on PATH.")),
    )
}

fn hub_no_longer_empty_error() -> WsErr {
    err("This hub is no longer empty — finish setup or delete it from the hub's settings.")
}

const PROJECT_BOT_PLAYBOOK: &str = include_str!("project_bot_playbook.md");
const PROJECT_BOT_HEARTBEAT_PROMPT: &str = concat!(
    "Watch this hub's threads. When a thread finishes, dies, errors, hits a quota limit, or is interrupted, reply in this chat with a short status. Review the outcome and update decisions.md. ",
    "Synara's health monitor owns bounded retries. Report terminal failures and blockers; do not create replacement threads without a new explicit user request.",
    " Do not expand scope. Do not ask the user to start a goal. If everything is on track and nothing needs the user's attention, reply with exactly \"SILENT\" — no other text."
);
const PROJECT_BOT_WATCH_RULES: &str = concat!(
    "Threads you start stay your job. Synara delivers completion and failure reports in this chat. Review each report and reply only when an outcome or blocker needs attention. ",
    "Synara's health monitor owns bounded retries. Report terminal failures and blockers; do not create replacement threads without a new explicit user request.",
    " Do not ask the user to start a goal. Goals are optional."
);
const MEMORY_SEED_CONTENT: &str =
    "# Memory\n\nCurated memory. Threads write their own notes under memory/threads/.\n";
const SEED_DOCUMENTS: &[(&str, &str)] = &[
    ("overview.md", "# Overview\n\nCoordinator is not configured.\n"),
    ("instructions.md", "# Instructions\n\n"),
    ("notes.md", "# Notes\n\n"),
    ("decisions.md", "# Decisions\n\n"),
    ("archived.md", "# Archived\n\n"),
    ("artifacts/index.md", "# Artifacts\n\n"),
    ("docs/project-bot.md", PROJECT_BOT_PLAYBOOK),
    ("internal/manifest.json", "{}\n"),
    ("memory/MEMORY.md", MEMORY_SEED_CONTENT),
];

fn seed_document_content(logical_path: &str) -> Option<&'static str> {
    SEED_DOCUMENTS
        .iter()
        .find_map(|(path, content)| (*path == logical_path).then_some(*content))
}

fn is_pristine_seed_document(logical_path: &str, content_hash: &str) -> bool {
    seed_document_content(logical_path).is_some_and(|content| {
        format!("{:x}", Sha256::digest(content.as_bytes())) == content_hash
    })
}

fn list_visible_library_entries(dir: &PathBuf) -> Result<Vec<(String, bool)>, WsErr> {
    const IGNORED: &[&str] = &[
        ".DS_Store",
        "Thumbs.db",
        ".gitkeep",
        ".gitignore",
        ".gitattributes",
        ".synara-library",
    ];
    let entries = std::fs::read_dir(dir)
        .map_err(|_| err("Failed to list the hub library."))?;
    let mut visible = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| err("Failed to list the hub library."))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if IGNORED.contains(&name.as_str()) || name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|_| err("Failed to list the hub library."))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            visible.push((name, true));
        } else if file_type.is_file() {
            visible.push((name, false));
        }
    }
    Ok(visible)
}

fn library_is_empty(root: &PathBuf) -> Result<bool, WsErr> {
    let metadata = match std::fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(_) => return Err(err("Could not inspect the hub's library.")),
    };
    if !metadata.is_dir() {
        return Ok(true);
    }
    let top = list_visible_library_entries(root)?;
    if top.is_empty() {
        return Ok(true);
    }
    if top.len() == 1 && top[0].0 == "Artifacts" && top[0].1 {
        return Ok(list_visible_library_entries(&root.join("Artifacts"))?.is_empty());
    }
    Ok(false)
}

fn with_state_copy<T>(
    message: &'static str,
    f: impl FnOnce(&Connection) -> Result<T, WsErr>,
) -> Result<T, WsErr> {
    let Some(copy) = open_state_copy() else {
        return Err(err(message));
    };
    f(&copy.conn)
}

fn sval(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<String>>(idx) {
        Ok(Some(s)) => Value::String(s),
        _ => Value::Null,
    }
}

fn ival(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<i64>>(idx) {
        Ok(Some(n)) => json!(n),
        _ => Value::Null,
    }
}

fn bval(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<i64>>(idx) {
        Ok(Some(1)) => Value::Bool(true),
        _ => Value::Bool(false),
    }
}

fn jval(row: &rusqlite::Row, idx: usize) -> Value {
    match row.get::<_, Option<String>>(idx) {
        Ok(Some(s)) => serde_json::from_str(&s).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

// ---- list cursor (packages/shared encodeProjectAgentListCursor) ----

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(data: &str) -> String {
    let b = data.as_bytes();
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((*chunk.get(1).unwrap_or(&0) as u32) << 8)
            | (*chunk.get(2).unwrap_or(&0) as u32);
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(B64[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(B64[n as usize & 63] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let mut table = [255u8; 256];
    for (i, c) in B64.iter().enumerate() {
        table[*c as usize] = i as u8;
    }
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            let v = table[*c as usize];
            if v == 255 {
                return None;
            }
            n |= (v as u32) << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

struct Cursor {
    created_at: String,
    id: String,
    sequence: Option<i64>,
}

fn decode_cursor(raw: Option<&str>) -> Option<Cursor> {
    let raw = raw?;
    let decoded = b64url_decode(raw)?;
    let text = String::from_utf8(decoded).ok()?;
    let split = text.find('\t')?;
    if split == 0 {
        return None;
    }
    let remainder = &text[split + 1..];
    let (id, sequence) = match remainder.find('\t') {
        None => (remainder, None),
        Some(i) => {
            let seq_raw = &remainder[i + 1..];
            let sequence = if seq_raw.is_empty() {
                None
            } else {
                seq_raw.parse::<i64>().ok()
            };
            (&remainder[..i], sequence)
        }
    };
    Some(Cursor {
        created_at: text[..split].to_string(),
        id: id.to_string(),
        sequence,
    })
}

fn encode_cursor(created_at: &str, id: &str, sequence: Option<i64>) -> String {
    let seq = sequence.map(|n| n.to_string()).unwrap_or_default();
    b64url_encode(&format!("{created_at}\t{id}\t{seq}"))
}

// ---- row builders ----

fn task_row(conn: &Connection, row: &rusqlite::Row) -> Result<Value, WsErr> {
    let id: String = row.get(0).map_err(|e| err(e.to_string()))?;
    let mut deps = conn
        .prepare(
            "SELECT depends_on_task_id FROM project_agent_task_dependencies WHERE task_id = ?1",
        )
        .map_err(|e| err(e.to_string()))?;
    let depends: Vec<Value> = deps
        .query_map([&id], |r| r.get::<_, String>(0))
        .map_err(|e| err(e.to_string()))?
        .filter_map(|d| d.ok().map(Value::String))
        .collect();
    Ok(json!({
        "id": id,
        "projectId": sval(row, 1),
        "goalId": sval(row, 2),
        "title": sval(row, 3),
        "description": sval(row, 4),
        "acceptanceCriteria": sval(row, 5),
        "status": sval(row, 6),
        "assignedThreadId": sval(row, 7),
        "repairCount": ival(row, 8),
        "archivedAt": sval(row, 9),
        "revision": ival(row, 10),
        "createdAt": sval(row, 11),
        "updatedAt": sval(row, 12),
        "dependsOnTaskIds": depends,
    }))
}

// ---- shared queries ----

fn query_tasks(
    conn: &Connection,
    project_id: &str,
    goal_id: Option<&str>,
    include_archived: bool,
    limit: i64,
    cursor: Option<&Cursor>,
) -> Result<Vec<Value>, WsErr> {
    let mut sql = String::from(
        "SELECT task_id, project_id, goal_id, title, description, acceptance_criteria, status, \
         assigned_thread_id, repair_count, archived_at, revision, created_at, updated_at \
         FROM project_agent_tasks WHERE project_id = ?1",
    );
    let mut params: Vec<rusqlite::types::Value> = vec![project_id.to_string().into()];
    if let Some(g) = goal_id {
        sql.push_str(" AND goal_id = ?");
        params.push(g.to_string().into());
    }
    if !include_archived {
        sql.push_str(" AND archived_at IS NULL");
    }
    if let Some(c) = cursor {
        sql.push_str(" AND (created_at < ? OR (created_at = ? AND task_id < ?))");
        params.push(c.created_at.clone().into());
        params.push(c.created_at.clone().into());
        params.push(c.id.clone().into());
    }
    sql.push_str(" ORDER BY created_at DESC, task_id DESC LIMIT ?");
    params.push(limit.into());
    let mut stmt = conn.prepare(&sql).map_err(|e| err(e.to_string()))?;
    let mut rows = stmt
        .query(params_from_iter(params))
        .map_err(|e| err(e.to_string()))?;
    let mut tasks = Vec::new();
    while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
        tasks.push(task_row(conn, row)?);
    }
    Ok(tasks)
}

fn query_activity(
    conn: &Connection,
    project_id: &str,
    limit: i64,
    cursor: Option<&Cursor>,
) -> Result<Vec<Value>, WsErr> {
    let mut sql = String::from(
        "SELECT activity_id, project_id, sequence, kind, actor_kind, actor_thread_id, \
         goal_id, task_id, source_json, summary, created_at \
         FROM project_agent_activity WHERE project_id = ?1",
    );
    let mut params: Vec<rusqlite::types::Value> = vec![project_id.to_string().into()];
    if let Some(c) = cursor {
        if let Some(seq) = c.sequence {
            sql.push_str(" AND sequence < ?");
            params.push(seq.into());
        } else {
            sql.push_str(" AND (created_at < ? OR (created_at = ? AND activity_id < ?))");
            params.push(c.created_at.clone().into());
            params.push(c.created_at.clone().into());
            params.push(c.id.clone().into());
        }
    }
    sql.push_str(" ORDER BY sequence DESC LIMIT ?");
    params.push(limit.into());
    let mut stmt = conn.prepare(&sql).map_err(|e| err(e.to_string()))?;
    let mut rows = stmt
        .query(params_from_iter(params))
        .map_err(|e| err(e.to_string()))?;
    let mut activity = Vec::new();
    while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
        let seq: i64 = row.get(2).map_err(|e| err(e.to_string()))?;
        activity.push(json!({
            "id": sval(row, 0),
            "projectId": sval(row, 1),
            "sequence": seq,
            "kind": sval(row, 3),
            "actorKind": sval(row, 4),
            "actorThreadId": sval(row, 5),
            "goalId": sval(row, 6),
            "taskId": sval(row, 7),
            "source": jval(row, 8),
            "summary": sval(row, 9),
            "createdAt": sval(row, 10),
        }));
    }
    Ok(activity)
}

// ---- methods ----

const LIST_TASKS_PAGE_DEFAULT: i64 = 50;
const LIST_TASKS_PAGE_MAX: i64 = 100;

struct ListTasksQuery {
    project_id: String,
    goal_id: Option<String>,
    include_archived: bool,
    limit: i64,
    cursor: Option<Cursor>,
}

fn list_tasks_result(conn: &Connection, query: &ListTasksQuery) -> Result<Value, WsErr> {
    let tasks = query_tasks(
        conn,
        &query.project_id,
        query.goal_id.as_deref(),
        query.include_archived,
        query.limit,
        query.cursor.as_ref(),
    )
    .map_err(|_| err("Failed to list project tasks."))?;
    let next_cursor = if query.limit > 0 && tasks.len() as i64 == query.limit {
        let last = &tasks[tasks.len() - 1];
        Value::String(encode_cursor(
            last["createdAt"].as_str().unwrap_or_default(),
            last["id"].as_str().unwrap_or_default(),
            None,
        ))
    } else {
        Value::Null
    };
    Ok(json!({ "tasks": tasks, "nextCursor": next_cursor }))
}

fn list_tasks(payload: &Value) -> Result<Value, WsErr> {
    let query = ListTasksQuery {
        project_id: payload["projectId"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        goal_id: payload["goalId"].as_str().map(str::to_string),
        include_archived: payload["includeArchived"].as_bool().unwrap_or(false),
        limit: payload["limit"].as_i64().unwrap_or(LIST_TASKS_PAGE_DEFAULT),
        cursor: decode_cursor(payload["cursor"].as_str()),
    };
    with_state_copy("Failed to list project tasks.", move |conn| {
        list_tasks_result(conn, &query)
    })
}

fn parse_list_tasks_input(args: &Value) -> Result<ListTasksQuery, WsErr> {
    let project_id = match args.get("projectId") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(err("Invalid tool input: projectId"));
            }
            trimmed.to_string()
        }
        _ => return Err(err("Invalid tool input: projectId")),
    };
    let goal_id = match args.get("goalId") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(err("Invalid tool input: goalId"));
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err(err("Invalid tool input: goalId")),
    };
    let cursor = match args.get("cursor") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(err("Invalid tool input: cursor"));
            }
            decode_cursor(Some(trimmed))
        }
        Some(_) => return Err(err("Invalid tool input: cursor")),
    };
    let limit = match args.get("limit") {
        None => LIST_TASKS_PAGE_DEFAULT,
        Some(Value::Number(number)) => {
            let value = number.as_i64().or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite() && value.fract() == 0.0)
                    .and_then(|value| {
                        (value >= i64::MIN as f64 && value <= i64::MAX as f64)
                            .then_some(value as i64)
                    })
            });
            match value {
                Some(value) if (1..=LIST_TASKS_PAGE_MAX).contains(&value) => value,
                _ => return Err(err("Invalid tool input: limit")),
            }
        }
        Some(_) => return Err(err("Invalid tool input: limit")),
    };
    let include_archived = match args.get("includeArchived") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(err("Invalid tool input: includeArchived")),
    };
    Ok(ListTasksQuery {
        project_id,
        goal_id,
        include_archived,
        limit,
        cursor,
    })
}

pub(crate) fn list_tasks_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let copy = open_state_copy().ok_or_else(|| err("Failed to list project tasks."))?;
    let conn = &copy.conn;
    let principal = resolve_project_agent_thread_principal(conn, caller_thread)?;
    let query = parse_list_tasks_input(args)?;
    require_project_access(conn, &principal, &query.project_id)?;
    list_tasks_result(conn, &query)
}

fn list_activity(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let limit = payload["limit"].as_i64().unwrap_or(50);
    let cursor = decode_cursor(payload["cursor"].as_str());
    with_state_copy("Failed to list project activity.", move |conn| {
        let activity = query_activity(conn, &project_id, limit, cursor.as_ref())?;
        let next_cursor = if activity.len() as i64 == limit && !activity.is_empty() {
            let last = &activity[activity.len() - 1];
            Value::String(encode_cursor(
                last["createdAt"].as_str().unwrap_or_default(),
                last["id"].as_str().unwrap_or_default(),
                last["sequence"].as_i64(),
            ))
        } else {
            Value::Null
        };
        Ok(json!({ "activity": activity, "nextCursor": next_cursor }))
    })
}

fn list_documents(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let prefix = payload["prefix"].as_str().map(str::to_string);
    with_state_copy("Failed to list project documents.", move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT project_id, logical_path, revision, content_hash, disk_hash, \
                 conflict_pending, updated_at FROM project_agent_document_heads \
                 WHERE project_id = ?1 ORDER BY logical_path ASC",
            )
            .map_err(|e| err(e.to_string()))?;
        let mut rows = stmt.query([&project_id]).map_err(|e| err(e.to_string()))?;
        let mut documents = Vec::new();
        while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
            let logical_path: String = row.get(1).map_err(|e| err(e.to_string()))?;
            if let Some(p) = &prefix {
                if !logical_path.starts_with(p.as_str()) {
                    continue;
                }
            }
            documents.push(json!({
                "projectId": sval(row, 0),
                "logicalPath": logical_path,
                "revision": ival(row, 2),
                "contentHash": sval(row, 3),
                "diskHash": sval(row, 4),
                "conflictPending": bval(row, 5),
                "updatedAt": sval(row, 6),
            }));
        }
        Ok(json!({ "documents": documents }))
    })
}

fn normalize_doc_path(raw: &str) -> Result<String, WsErr> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return Err(err("Document path is empty."));
    }
    if trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || (trimmed.len() > 1
            && trimmed.as_bytes()[1] == b':'
            && trimmed.as_bytes()[0].is_ascii_alphabetic())
    {
        return Err(err("Document path must be relative."));
    }
    let segments: Vec<&str> = trimmed
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if segments.is_empty() {
        return Err(err("Document path is empty."));
    }
    for seg in &segments {
        if *seg == ".." || seg.contains('\0') {
            return Err(err(format!("Document path rejects segment \"{seg}\".")));
        }
    }
    Ok(segments.join("/"))
}

fn doc_context_path(project_id: &str, logical_path: &str) -> PathBuf {
    PathBuf::from(state_dir())
        .join("project-context")
        .join(project_id)
        .join(logical_path)
}

fn write_system_document_at_revision(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
    revision: i64,
    content: &str,
    now: &str,
) -> Result<(), WsErr> {
    write_system_document_at_revision_with_author(
        conn,
        project_id,
        logical_path,
        revision,
        content,
        now,
        None,
    )
}

fn write_system_document_at_revision_with_author(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
    revision: i64,
    content: &str,
    now: &str,
    author_thread_id: Option<&str>,
) -> Result<(), WsErr> {
    let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
    conn.execute(
        "INSERT INTO project_agent_documents \
         (revision_id, project_id, logical_path, revision, content, content_hash, \
          author_kind, author_thread_id, sources_json, created_at) \
         VALUES (?1,?2,?3,?4,?5,?6,'system',?7,'[]',?8)",
        rusqlite::params![
            crate::orchestration_engine::uuid_v4(),
            project_id,
            logical_path,
            revision,
            content,
            hash,
            author_thread_id,
            now,
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    conn.execute(
        "INSERT INTO project_agent_document_heads \
         (project_id, logical_path, revision, content_hash, disk_hash, conflict_pending, updated_at) \
         VALUES (?1,?2,?3,?4,?4,0,?5) \
         ON CONFLICT(project_id, logical_path) DO UPDATE SET \
          revision=excluded.revision, content_hash=excluded.content_hash, \
          disk_hash=excluded.disk_hash, conflict_pending=0, updated_at=excluded.updated_at",
        rusqlite::params![project_id, logical_path, revision, hash, now],
    )
    .map_err(|e| err(e.to_string()))?;
    let mirror = doc_context_path(project_id, logical_path);
    if let Some(parent) = mirror.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|_| err("Failed to materialize project document."))?;
    }
    crate::projects_fileops::atomic_write(&mirror, content.as_bytes())
        .map_err(|_| err("Failed to materialize project document."))?;
    Ok(())
}

fn ensure_project_bot_playbook(conn: &Connection, project_id: &str) -> Result<(), WsErr> {
    let existing: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT revision, content, author_kind FROM project_agent_documents \
             WHERE project_id = ?1 AND logical_path = 'docs/project-bot.md' \
             ORDER BY revision DESC LIMIT 1",
            [project_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let now = crate::todo::iso_now_ms();
    let Some((revision, content, author_kind)) = existing else {
        return write_system_document_at_revision(
            conn,
            project_id,
            "docs/project-bot.md",
            1,
            PROJECT_BOT_PLAYBOOK,
            &now,
        );
    };
    if content == PROJECT_BOT_PLAYBOOK || author_kind != "system" {
        return Ok(());
    }
    write_system_document_at_revision(
        conn,
        project_id,
        "docs/project-bot.md",
        revision + 1,
        PROJECT_BOT_PLAYBOOK,
        &now,
    )
}

struct ReadDocumentInput {
    project_id: String,
    logical_path: String,
    revision: Option<i64>,
}

fn parse_read_document_input(args: &Value) -> Result<ReadDocumentInput, WsErr> {
    let project_id = match args.get("projectId") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(err("Invalid tool input: projectId"));
            }
            trimmed.to_string()
        }
        _ => return Err(err("Invalid tool input: projectId")),
    };
    let logical_path = match args.get("logicalPath") {
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 512 {
                return Err(err("Invalid tool input: logicalPath"));
            }
            trimmed.to_string()
        }
        _ => return Err(err("Invalid tool input: logicalPath")),
    };
    let revision = match args.get("revision") {
        None => None,
        Some(Value::Number(number)) => {
            let value = number.as_i64().or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite() && value.fract() == 0.0)
                    .and_then(|value| {
                        (value >= i64::MIN as f64 && value <= i64::MAX as f64)
                            .then_some(value as i64)
                    })
            });
            match value {
                Some(value) if value >= 1 => Some(value),
                _ => return Err(err("Invalid tool input: revision")),
            }
        }
        Some(_) => return Err(err("Invalid tool input: revision")),
    };
    Ok(ReadDocumentInput {
        project_id,
        logical_path,
        revision,
    })
}

fn read_document_result(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
    revision: Option<i64>,
) -> Result<Value, WsErr> {
    let head = conn
        .query_row(
            "SELECT revision, content_hash, disk_hash, conflict_pending, updated_at \
             FROM project_agent_document_heads WHERE project_id = ?1 AND logical_path = ?2",
            rusqlite::params![project_id, logical_path],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let Some((h_rev, h_hash, h_disk, _h_conflict, h_updated)) = head else {
        return Err(err("Document was not found."));
    };
    // document revision (latest unless a specific revision was asked for)
    let mut sql = String::from(
        "SELECT revision_id, revision, content, content_hash, author_kind, author_thread_id, \
         sources_json, created_at FROM project_agent_documents \
         WHERE project_id = ?1 AND logical_path = ?2",
    );
    let mut params: Vec<rusqlite::types::Value> = vec![
        project_id.to_string().into(),
        logical_path.to_string().into(),
    ];
    if let Some(r) = revision {
        sql.push_str(" AND revision = ?");
        params.push(r.into());
    }
    sql.push_str(" ORDER BY revision DESC LIMIT 1");
    let doc = conn
        .query_row(&sql, params_from_iter(params), |row| {
            Ok(json!({
                "id": sval(row, 0),
                "projectId": project_id,
                "logicalPath": logical_path,
                "revision": row.get::<_, i64>(1)?,
                "content": row.get::<_, String>(2)?,
                "contentHash": row.get::<_, Option<String>>(3)?,
                "authorKind": row.get::<_, Option<String>>(4)?,
                "authorThreadId": row.get::<_, Option<String>>(5)?,
                "sources": match row.get::<_, Option<String>>(6)? {
                    Some(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
                    None => Value::Null,
                },
                "createdAt": row.get::<_, Option<String>>(7)?,
            }))
        })
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let Some(document) = doc else {
        return Err(err("Document revision was not found."));
    };
    // disk mirror: hash it when it exists and is a regular file
    let path = doc_context_path(project_id, logical_path);
    let disk_hash = std::fs::symlink_metadata(&path)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.is_file())
        .and_then(|_| {
            let mut f = std::fs::File::open(&path).ok()?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).ok()?;
            Some(format!("{:x}", Sha256::digest(&buf)))
        });
    let synced_marker = h_disk
        .clone()
        .unwrap_or_else(|| h_hash.clone().unwrap_or_default());
    let content_hash = h_hash.clone().unwrap_or_default();
    let conflict_pending = match &disk_hash {
        Some(dh) => *dh != synced_marker && *dh != content_hash,
        None => false,
    };
    let mut hist_stmt = conn
        .prepare(
            "SELECT revision, content_hash, author_kind, created_at FROM project_agent_documents \
             WHERE project_id = ?1 AND logical_path = ?2 ORDER BY revision DESC LIMIT 50",
        )
        .map_err(|e| err(e.to_string()))?;
    let mut hist_rows = hist_stmt
        .query(rusqlite::params![project_id, logical_path])
        .map_err(|e| err(e.to_string()))?;
    let mut history = Vec::new();
    while let Some(row) = hist_rows.next().map_err(|e| err(e.to_string()))? {
        history.push(json!({
            "revision": ival(row, 0),
            "contentHash": sval(row, 1),
            "authorKind": sval(row, 2),
            "createdAt": sval(row, 3),
        }));
    }
    Ok(json!({
        "head": {
            "projectId": project_id,
            "logicalPath": logical_path,
            "revision": h_rev,
            "contentHash": h_hash,
            "diskHash": disk_hash.map(Value::String).unwrap_or(Value::Null),
            "conflictPending": conflict_pending,
            "updatedAt": h_updated,
        },
        "document": document,
        "history": history,
    }))
}

fn read_document(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let logical_path = normalize_doc_path(payload["logicalPath"].as_str().unwrap_or(""))?;
    let revision = payload["revision"].as_i64();
    with_state_copy("Failed to read project document.", move |conn| {
        read_document_result(conn, &project_id, &logical_path, revision)
    })
}

pub(crate) fn read_document_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let copy = open_state_copy().ok_or_else(|| err("Failed to read project document."))?;
    let conn = &copy.conn;
    let principal = resolve_project_agent_thread_principal(conn, caller_thread)?;
    let input = parse_read_document_input(args)?;
    require_project_access(conn, &principal, &input.project_id)?;
    let logical_path = normalize_doc_path(&input.logical_path)?;
    read_document_result(conn, &input.project_id, &logical_path, input.revision)
}

// ---- synara_project_list_threads (listGroupThreads) ----

const LIST_GROUP_THREADS_TASK_LIMIT: i64 = 500;

struct GroupThreadShell {
    thread_id: String,
    title: String,
    project_id: String,
    archived: bool,
    updated_at: Option<String>,
    pending_approvals: bool,
    pending_user_input: bool,
    session_status: Option<String>,
    latest_turn_state: Option<String>,
    latest_turn_started: bool,
    latest_turn_completed: bool,
    pull_request_state: Option<String>,
    pull_request_url: Option<String>,
    pull_request_is_draft: Option<bool>,
}

#[derive(Default)]
struct GroupThreadStateInput {
    archived: bool,
    has_pending_approvals: bool,
    has_pending_user_input: bool,
    needs_you: bool,
    index_archived: bool,
    has_latest_turn: bool,
    latest_turn_state: Option<String>,
    latest_turn_started: bool,
    latest_turn_completed: bool,
    session_status: Option<String>,
    task_status: Option<String>,
    task_archived: bool,
    pull_request_state: Option<String>,
    pull_request_is_draft: Option<bool>,
}

fn can_session_answer_pending_requests(session_status: Option<&str>) -> bool {
    match session_status {
        None => true,
        Some(status) => !matches!(status, "closed" | "error" | "stopped"),
    }
}

fn is_latest_turn_settled(input: &GroupThreadStateInput) -> bool {
    if !input.latest_turn_started {
        return false;
    }
    if !input.latest_turn_completed {
        return false;
    }
    if matches!(
        input.latest_turn_state.as_deref(),
        Some("interrupted") | Some("error")
    ) {
        return true;
    }
    match input.session_status.as_deref() {
        None => true,
        Some(status) => status != "running",
    }
}

fn has_live_latest_turn(input: &GroupThreadStateInput) -> bool {
    input.latest_turn_started && !is_latest_turn_settled(input)
}

fn is_thread_actively_working(input: &GroupThreadStateInput) -> bool {
    input.session_status.as_deref() == Some("running")
        && (!input.has_latest_turn || has_live_latest_turn(input))
}

fn is_group_thread_errored(input: &GroupThreadStateInput) -> bool {
    input.session_status.as_deref() == Some("error")
        || (input.latest_turn_state.as_deref() == Some("error") && is_latest_turn_settled(input))
}

fn resolve_group_thread_state(input: &GroupThreadStateInput) -> &'static str {
    if input.archived
        || input.index_archived
        || input.task_archived
        || matches!(input.task_status.as_deref(), Some("done") | Some("cancelled"))
    {
        return "resolved";
    }
    let can_answer = can_session_answer_pending_requests(input.session_status.as_deref());
    let has_pending_request =
        can_answer && (input.has_pending_approvals || input.has_pending_user_input);
    if has_pending_request || input.needs_you || is_group_thread_errored(input) {
        return "waiting";
    }
    let session_status = input.session_status.as_deref();
    if is_thread_actively_working(input)
        || matches!(session_status, Some("connecting") | Some("starting"))
    {
        return "working";
    }
    if input.pull_request_state.as_deref() == Some("open")
        && input.pull_request_is_draft != Some(true)
    {
        return "review";
    }
    if input
        .pull_request_state
        .as_deref()
        .is_some_and(|state| state != "open")
    {
        return "resolved";
    }
    "idle"
}

fn group_thread_state_label(state: &str) -> &'static str {
    match state {
        "waiting" => "Waiting on you",
        "working" => "Working",
        "review" => "Ready for review",
        "landing" => "Landing",
        "idle" => "Idle",
        "resolved" => "Resolved",
        _ => "",
    }
}

fn group_thread_state_order(state: &str) -> u8 {
    match state {
        "waiting" => 0,
        "working" => 1,
        "review" => 2,
        "landing" => 3,
        "idle" => 4,
        "resolved" => 5,
        _ => 9,
    }
}

fn parse_list_group_threads_input(args: &Value) -> Result<String, WsErr> {
    match args.get("projectId") {
        Some(Value::String(project_id)) if !project_id.trim().is_empty() => {
            Ok(project_id.trim().to_string())
        }
        _ => Err(err("Invalid tool input: projectId")),
    }
}

pub(crate) fn list_group_threads_for_thread(
    args: &Value,
    caller_thread: &str,
) -> Result<Value, WsErr> {
    let copy = open_state_copy().ok_or_else(|| err("Failed to load hub threads."))?;
    let conn = &copy.conn;
    let principal = resolve_project_agent_thread_principal(conn, caller_thread)?;
    let project_id = parse_list_group_threads_input(args)?;
    list_group_threads_result(conn, &principal, &project_id)
}

fn list_group_threads_result(
    conn: &Connection,
    principal: &ProjectAgentThreadPrincipal,
    project_id: &str,
) -> Result<Value, WsErr> {
    if !(principal.kind == "coordinator" && principal.project_id == project_id) {
        return Err(err("Only the hub's coordinator can list hub threads."));
    }
    require_hub_project(conn, project_id)?;
    let coordinator_thread_id: String = conn
        .query_row(
            "SELECT coordinator_thread_id FROM project_agent_configs WHERE project_id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| err(error.to_string()))?
        .ok_or_else(|| err("Project Coordinator is not configured."))?;

    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_id = |id: String| {
        if id != coordinator_thread_id && seen.insert(id.clone()) {
            ids.push(id);
        }
    };

    {
        let mut stmt = conn
            .prepare(
                "SELECT thread_id FROM projection_threads \
                 WHERE project_id = ?1 AND deleted_at IS NULL ORDER BY thread_id",
            )
            .map_err(|error| err(error.to_string()))?;
        let mut rows = stmt.query([project_id]).map_err(|error| err(error.to_string()))?;
        while let Some(row) = rows.next().map_err(|error| err(error.to_string()))? {
            push_id(row.get::<_, String>(0).map_err(|error| err(error.to_string()))?);
        }
    }

    let mut index_archived: HashMap<String, bool> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, archived FROM project_agent_thread_index \
                 WHERE project_id = ?1 ORDER BY thread_id",
            )
            .map_err(|error| err(error.to_string()))?;
        let mut rows = stmt.query([project_id]).map_err(|error| err(error.to_string()))?;
        while let Some(row) = rows.next().map_err(|error| err(error.to_string()))? {
            let thread_id: String = row.get(0).map_err(|error| err(error.to_string()))?;
            let archived: i64 = row.get(1).unwrap_or(0);
            index_archived.insert(thread_id.clone(), archived != 0);
            push_id(thread_id);
        }
    }

    let mut task_by_thread: HashMap<String, (String, String, bool)> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT task_id, assigned_thread_id, status, archived_at \
                 FROM project_agent_tasks WHERE project_id = ?1 \
                 ORDER BY created_at DESC, task_id DESC LIMIT ?2",
            )
            .map_err(|error| err(error.to_string()))?;
        let mut rows = stmt
            .query(rusqlite::params![project_id, LIST_GROUP_THREADS_TASK_LIMIT])
            .map_err(|error| err(error.to_string()))?;
        while let Some(row) = rows.next().map_err(|error| err(error.to_string()))? {
            let task_id: String = row.get(0).map_err(|error| err(error.to_string()))?;
            let assigned: Option<String> = row.get(1).map_err(|error| err(error.to_string()))?;
            let status: String = row.get(2).map_err(|error| err(error.to_string()))?;
            let archived_at: Option<String> = row.get(3).map_err(|error| err(error.to_string()))?;
            if let Some(thread_id) = assigned {
                push_id(thread_id.clone());
                task_by_thread.insert(thread_id, (task_id, status, archived_at.is_some()));
            }
        }
    }

    let mut needs_you: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT thread_id, needs_you FROM project_agent_managed_workers \
                 WHERE project_id = ?1 ORDER BY thread_id",
            )
            .map_err(|error| err(error.to_string()))?;
        let mut rows = stmt.query([project_id]).map_err(|error| err(error.to_string()))?;
        while let Some(row) = rows.next().map_err(|error| err(error.to_string()))? {
            let thread_id: String = row.get(0).map_err(|error| err(error.to_string()))?;
            let flag: i64 = row.get(1).unwrap_or(0);
            if flag != 0 {
                needs_you.insert(thread_id.clone());
            }
            push_id(thread_id);
        }
    }

    let shells: Vec<GroupThreadShell> = ids
        .iter()
        .filter_map(|thread_id| load_group_thread_shell(conn, thread_id))
        .collect();

    let mut project_titles: HashMap<String, Option<String>> = HashMap::new();
    for shell in &shells {
        if !project_titles.contains_key(&shell.project_id) {
            let title: Option<String> = conn
                .query_row(
                    "SELECT title FROM projection_projects \
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [&shell.project_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| err(error.to_string()))?;
            project_titles.insert(shell.project_id.clone(), title);
        }
    }

    let mut entries: Vec<(u8, Option<String>, Value)> = shells
        .into_iter()
        .map(|shell| {
            let task = task_by_thread.get(&shell.thread_id);
            let state = resolve_group_thread_state(&GroupThreadStateInput {
                archived: shell.archived,
                has_pending_approvals: shell.pending_approvals,
                has_pending_user_input: shell.pending_user_input,
                needs_you: needs_you.contains(&shell.thread_id),
                index_archived: index_archived
                    .get(&shell.thread_id)
                    .copied()
                    .unwrap_or(false),
                has_latest_turn: shell.latest_turn_state.is_some(),
                latest_turn_state: shell.latest_turn_state.clone(),
                latest_turn_started: shell.latest_turn_started,
                latest_turn_completed: shell.latest_turn_completed,
                session_status: shell.session_status.clone(),
                task_status: task.map(|(_, status, _)| status.clone()),
                task_archived: task.is_some_and(|(_, _, archived)| *archived),
                pull_request_state: shell.pull_request_state.clone(),
                pull_request_is_draft: shell.pull_request_is_draft,
            });
            let mut entry = json!({
                "threadId": shell.thread_id,
                "title": shell.title,
                "projectId": shell.project_id,
                "projectTitle": project_titles
                    .get(&shell.project_id)
                    .cloned()
                    .flatten(),
                "state": state,
                "stateLabel": group_thread_state_label(state),
                "taskId": task.map(|(task_id, _, _)| task_id.clone()),
                "pullRequestUrl": shell.pull_request_url,
                "pullRequestState": shell.pull_request_state,
                "updatedAt": shell.updated_at,
            });
            if let (Some(object), Some(is_draft)) =
                (entry.as_object_mut(), shell.pull_request_is_draft)
            {
                object.insert("pullRequestIsDraft".into(), json!(is_draft));
            }
            (
                group_thread_state_order(state),
                shell.updated_at,
                entry,
            )
        })
        .collect();

    entries.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| right.1.cmp(&left.1))
    });

    Ok(json!({
        "threads": entries.into_iter().map(|(_, _, entry)| entry).collect::<Vec<_>>(),
    }))
}

fn load_group_thread_shell(conn: &Connection, thread_id: &str) -> Option<GroupThreadShell> {
    conn.query_row(
        "SELECT t.thread_id, t.title, t.project_id, t.archived_at, t.updated_at, \
                t.pending_approval_count, t.pending_user_input_count, t.last_known_pr_json, \
                (SELECT s.status FROM projection_thread_sessions s WHERE s.thread_id = t.thread_id), \
                (SELECT tu.state FROM projection_turns tu WHERE tu.thread_id = t.thread_id \
                   ORDER BY COALESCE(tu.started_at, tu.requested_at) DESC LIMIT 1), \
                (SELECT tu.started_at FROM projection_turns tu WHERE tu.thread_id = t.thread_id \
                   ORDER BY COALESCE(tu.started_at, tu.requested_at) DESC LIMIT 1), \
                (SELECT tu.completed_at FROM projection_turns tu WHERE tu.thread_id = t.thread_id \
                   ORDER BY COALESCE(tu.started_at, tu.requested_at) DESC LIMIT 1) \
         FROM projection_threads t WHERE t.thread_id = ?1 AND t.deleted_at IS NULL",
        [thread_id],
        |row| {
            let pull_request = row
                .get::<_, Option<String>>(7)?
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            Ok(GroupThreadShell {
                thread_id: row.get(0)?,
                title: row.get(1)?,
                project_id: row.get(2)?,
                archived: row.get::<_, Option<String>>(3)?.is_some(),
                updated_at: row.get(4)?,
                pending_approvals: row.get::<_, Option<i64>>(5)?.unwrap_or(0) > 0,
                pending_user_input: row.get::<_, Option<i64>>(6)?.unwrap_or(0) > 0,
                session_status: row.get(8)?,
                latest_turn_state: row.get(9)?,
                latest_turn_started: row
                    .get::<_, Option<String>>(10)?
                    .is_some_and(|value| !value.is_empty()),
                latest_turn_completed: row
                    .get::<_, Option<String>>(11)?
                    .is_some_and(|value| !value.is_empty()),
                pull_request_state: pull_request
                    .as_ref()
                    .and_then(|value| value.get("state"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                pull_request_url: pull_request
                    .as_ref()
                    .and_then(|value| value.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                pull_request_is_draft: pull_request
                    .as_ref()
                    .and_then(|value| value.get("isDraft"))
                    .and_then(Value::as_bool),
            })
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn list_thread_index(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    with_state_copy("Failed to list project threads.", move |conn| {
        let mut stmt = conn
            .prepare(
                "SELECT project_id, thread_id, excluded, archived, summary_status, \
                 last_updated_at, last_summarized_at FROM project_agent_thread_index \
                 WHERE project_id = ?1 ORDER BY last_updated_at DESC",
            )
            .map_err(|e| err(e.to_string()))?;
        let mut rows = stmt.query([&project_id]).map_err(|e| err(e.to_string()))?;
        let mut threads = Vec::new();
        while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
            threads.push(json!({
                "projectId": sval(row, 0),
                "threadId": sval(row, 1),
                "excluded": bval(row, 2),
                "archived": bval(row, 3),
                "summaryStatus": sval(row, 4),
                "lastUpdatedAt": sval(row, 5),
                "lastSummarizedAt": sval(row, 6),
            }));
        }
        Ok(json!({ "threads": threads }))
    })
}

fn list_evidence(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let task_id = payload["taskId"].as_str().unwrap_or_default().to_string();
    with_state_copy("Failed to list task evidence.", move |conn| {
        let task_project: Option<String> = conn
            .query_row(
                "SELECT project_id FROM project_agent_tasks WHERE task_id = ?1",
                [&task_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let Some(tp) = task_project else {
            return Err(err("Task was not found."));
        };
        if tp != project_id {
            return Err(err("Task does not belong to this project."));
        }
        let mut stmt = conn
            .prepare(
                "SELECT evidence_id, project_id, task_id, attempt_id, kind, classification, \
                 author_kind, author_thread_id, source_thread_id, source_message_id, \
                 source_turn_id, summary, created_at FROM project_agent_evidence \
                 WHERE task_id = ?1 ORDER BY created_at DESC",
            )
            .map_err(|e| err(e.to_string()))?;
        let mut rows = stmt.query([&task_id]).map_err(|e| err(e.to_string()))?;
        let mut evidence = Vec::new();
        while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
            evidence.push(json!({
                "id": sval(row, 0),
                "projectId": sval(row, 1),
                "taskId": sval(row, 2),
                "attemptId": sval(row, 3),
                "kind": sval(row, 4),
                "classification": sval(row, 5),
                "authorKind": sval(row, 6),
                "authorThreadId": sval(row, 7),
                "sourceThreadId": sval(row, 8),
                "sourceMessageId": sval(row, 9),
                "sourceTurnId": sval(row, 10),
                "summary": sval(row, 11),
                "createdAt": sval(row, 12),
            }));
        }
        Ok(json!({ "evidence": evidence }))
    })
}

// ---- coordinator status + workspace roots ----

/// packages/shared normalizeWorkspaceRootForComparison.
fn normalize_root(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let windows_like = {
        let bytes = trimmed.as_bytes();
        (bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes
                .get(2)
                .map_or(true, |byte| matches!(byte, b'/' | b'\\')))
            || trimmed.starts_with("\\\\")
            || trimmed.starts_with("//")
    };
    let slashed = trimmed.replace('\\', "/");
    let windows_drive_root = slashed.len() >= 3
        && slashed.as_bytes()[0].is_ascii_alphabetic()
        && slashed.as_bytes()[1] == b':'
        && slashed[2..].chars().all(|c| c == '/');
    let (prefix, rest) = if slashed.starts_with("//") {
        ("//", &slashed[2..])
    } else if slashed.starts_with('/') {
        ("/", &slashed[1..])
    } else {
        ("", slashed.as_str())
    };
    let mut body = String::new();
    let mut prev_slash = false;
    for c in rest.chars() {
        if c == '/' {
            if !prev_slash {
                body.push(c);
            }
            prev_slash = true;
        } else {
            body.push(c);
            prev_slash = false;
        }
    }
    while body.ends_with('/') {
        body.pop();
    }
    let mut normalized = if !prefix.is_empty() {
        format!("{prefix}{body}")
    } else {
        body
    };
    if windows_drive_root {
        normalized = format!("{}/", &slashed[..2]);
    }
    if normalized.is_empty() {
        normalized = prefix.to_string();
    }
    // macOS /private aliasing.
    for p in ["/private/var/", "/private/tmp/"] {
        if let Some(stripped) = normalized.strip_prefix(p) {
            normalized = format!("/{}/{}", &p[8..], stripped);
            break;
        }
    }
    if windows_like {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn root_within(candidate: &str, ancestor: &str) -> bool {
    let c = normalize_root(candidate);
    let a = normalize_root(ancestor);
    if c.is_empty() || a.is_empty() {
        return false;
    }
    if c == a {
        return true;
    }
    let prefix = if a.ends_with('/') { a } else { format!("{a}/") };
    c.starts_with(&prefix)
}

fn home_dir() -> String {
    crate::server_lifecycle::user_home_dir()
}

/// Live thread state the coordinator-status resolver needs.
struct ThreadState {
    archived: bool,
    pending_ok: bool,
    working: bool,
    session_starting: bool,
}

fn thread_state(conn: &Connection, thread_id: &str) -> Option<ThreadState> {
    // projection_threads
    let (archived, approvals, inputs) = conn
        .query_row(
            "SELECT archived_at, pending_approval_count, pending_user_input_count \
             FROM projection_threads WHERE thread_id = ?1",
            [thread_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.is_some(),
                    r.get::<_, i64>(1).unwrap_or(0),
                    r.get::<_, i64>(2).unwrap_or(0),
                ))
            },
        )
        .optional()
        .ok()??;
    // session: no orchestration_status column in this schema → status only
    let session_status: Option<String> = conn
        .query_row(
            "SELECT status FROM projection_thread_sessions WHERE thread_id = ?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let can_answer = match &session_status {
        None => true,
        Some(s) => !matches!(s.as_str(), "closed" | "error" | "stopped"),
    };
    let pending_ok = can_answer && (approvals > 0 || inputs > 0);
    // latest turn: prefer latest_turn_id, else latest started
    let latest_turn_id: Option<String> = conn
        .query_row(
            "SELECT latest_turn_id FROM projection_threads WHERE thread_id = ?1",
            [thread_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let turn: Option<(String, Option<String>, Option<String>)> = if let Some(lt) = latest_turn_id {
        conn.query_row(
            "SELECT state, started_at, completed_at FROM projection_turns WHERE turn_id = ?1",
            [lt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    } else {
        conn.query_row(
            "SELECT state, started_at, completed_at FROM projection_turns \
             WHERE thread_id = ?1 ORDER BY started_at DESC LIMIT 1",
            [thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .ok()
        .flatten()
    };
    // isThreadActivelyWorking: session running AND no completed latest turn
    let working = if session_status.as_deref() == Some("running") {
        match &turn {
            None => true,
            Some((state, started, completed)) => {
                // hasLiveLatestTurn = started && !settled
                let settled = match (started, completed) {
                    (None, _) | (_, None) => false,
                    (Some(_), Some(_)) => {
                        if state == "interrupted" || state == "error" {
                            true
                        } else {
                            // session exists and is running → not settled
                            false
                        }
                    }
                };
                started.is_some() && !settled
            }
        }
    } else {
        false
    };
    let session_starting = matches!(
        session_status.as_deref(),
        Some("connecting") | Some("starting")
    );
    Some(ThreadState {
        archived,
        pending_ok,
        working,
        session_starting,
    })
}

/// resolveGroupCoordinatorStatus — configured is always true here.
fn coordinator_status(goal_status: Option<&str>, thread: Option<ThreadState>) -> &'static str {
    match goal_status {
        Some("paused") => return "paused",
        Some("stopped") | Some("cancelled") => return "stopped",
        Some("active") => return "running",
        _ => {}
    }
    match thread {
        None => "idle",
        Some(t) => {
            if t.archived {
                "idle"
            } else if t.pending_ok || t.working || t.session_starting {
                "running"
            } else {
                "idle"
            }
        }
    }
}

fn linked_ids(conn: &Connection, project_id: &str) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT linked_project_id FROM project_agent_linked_projects WHERE project_id = ?1",
    ) {
        if let Ok(rows) = stmt.query_map([project_id], |r| r.get::<_, String>(0)) {
            out = rows.filter_map(|r| r.ok().map(Value::String)).collect();
        }
    }
    out
}

fn seed_instructions_hash() -> String {
    format!("{:x}", Sha256::digest(b"# Instructions\n\n"))
}

fn is_group_coordinator_host(kind: Option<&str>, workspace_root: Option<&str>) -> bool {
    let (Some(k), Some(w)) = (kind, workspace_root) else {
        return false;
    };
    let (_, _, studio_root, groups_root) = crate::server_lifecycle::canonical_workspace_roots();
    match k {
        "studio" => root_within(w, &studio_root.to_string_lossy()),
        "group" => root_within(w, &groups_root.to_string_lossy()),
        _ => false,
    }
}

fn list_summaries(payload: &Value) -> Result<Value, WsErr> {
    let _ = payload;
    with_state_copy("Failed to list project agents.", move |conn| {
        // summary rows: config + active/paused goal + instructions hash
        let mut stmt = conn
            .prepare(
                "SELECT c.project_id, c.coordinator_name, c.coordinator_thread_id, \
                 c.coordinator_icon, c.coordinator_color, c.revision, c.paused_at, \
                 c.archived_at, g.status, c.goal, dh.content_hash \
                 FROM project_agent_configs c \
                 LEFT JOIN project_agent_goals g ON g.project_id = c.project_id \
                   AND g.status IN ('active','paused') \
                 LEFT JOIN project_agent_document_heads dh ON dh.project_id = c.project_id \
                   AND dh.logical_path = 'instructions.md'",
            )
            .map_err(|e| err(e.to_string()))?;
        let mut rows = stmt.query([]).map_err(|e| err(e.to_string()))?;
        let mut summaries = Vec::new();
        let seed_hash = seed_instructions_hash();
        while let Some(row) = rows.next().map_err(|e| err(e.to_string()))? {
            let project_id: String = row.get(0).map_err(|e| err(e.to_string()))?;
            let coord_thread: Option<String> = row.get(2).map_err(|e| err(e.to_string()))?;
            let goal_status: Option<String> = row.get(8).map_err(|e| err(e.to_string()))?;
            let goal: Option<String> = row.get(9).map_err(|e| err(e.to_string()))?;
            let instr_hash: Option<String> = row.get(10).map_err(|e| err(e.to_string()))?;
            // project shell: must be a group/studio container under its root
            let shell = conn
                .query_row(
                    "SELECT kind, workspace_root FROM projection_projects WHERE project_id = ?1",
                    [&project_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| err(e.to_string()))?;
            let Some((kind, wroot)) = shell else { continue };
            if !is_group_coordinator_host(kind.as_deref(), wroot.as_deref()) {
                continue;
            }
            // members: thread index (visible) + task-assigned live + coordinator
            let mut member_ids: Vec<String> = Vec::new();
            let mut member_stmt = conn
                .prepare(
                    "SELECT thread_id FROM project_agent_thread_index \
                     WHERE project_id = ?1 AND excluded = 0 AND archived = 0 \
                     UNION \
                     SELECT assigned_thread_id FROM project_agent_tasks \
                     WHERE project_id = ?1 AND assigned_thread_id IS NOT NULL \
                       AND archived_at IS NULL \
                       AND status IN ('planned','ready','running','blocked','review')",
                )
                .map_err(|e| err(e.to_string()))?;
            let mrows = member_stmt
                .query_map([&project_id], |r| r.get::<_, String>(0))
                .map_err(|e| err(e.to_string()))?;
            for m in mrows.flatten() {
                member_ids.push(m);
            }
            if let Some(ct) = &coord_thread {
                member_ids.retain(|id| id != ct);
                member_ids.insert(0, ct.clone());
            }
            // needsYou workers
            let mut needs_you: Vec<String> = Vec::new();
            if let Ok(mut ws) = conn.prepare(
                "SELECT thread_id FROM project_agent_managed_workers \
                 WHERE project_id = ?1 AND needs_you = 1",
            ) {
                if let Ok(wrows) = ws.query_map([&project_id], |r| r.get::<_, String>(0)) {
                    needs_you = wrows.flatten().collect();
                }
            }
            let ts = coord_thread.as_deref().and_then(|t| thread_state(conn, t));
            summaries.push(json!({
                "projectId": project_id,
                "configured": true,
                "coordinatorName": sval(row, 1),
                "coordinatorThreadId": coord_thread.map(Value::String).unwrap_or(Value::Null),
                "coordinatorIcon": sval(row, 3),
                "coordinatorColor": sval(row, 4),
                "coordinatorStatus": coordinator_status(goal_status.as_deref(), ts),
                "revision": ival(row, 5),
                "pausedAt": sval(row, 6),
                "archivedAt": sval(row, 7),
                "memberThreadIds": member_ids,
                "needsYouThreadIds": needs_you,
                "linkedProjectIds": linked_ids(conn, &project_id),
                "hasGoal": goal_status.is_some()
                    || goal.as_ref().map(|g| !g.trim().is_empty()).unwrap_or(false),
                "instructionsConfigured": instr_hash
                    .as_ref()
                    .map(|h| *h != seed_hash)
                    .unwrap_or(false),
            }));
        }
        Ok(json!({ "summaries": summaries }))
    })
}

// ---- getOverview ----

fn config_wire(conn: &Connection, project_id: &str) -> Result<Option<Value>, WsErr> {
    let row = conn
        .query_row(
            "SELECT coordinator_thread_id, coordinator_name, coordinator_model_selection_json, \
             coordinator_provider_options_json, worker_routing_json, limits_json, capture_enabled, \
             enabled, automation_id, revision, created_at, updated_at, disabled_at, goal, icon, \
             coordinator_icon, coordinator_color, auto_memory_enabled, library_path, \
             library_remote_url, library_push_on_change, paused_at, archived_at, \
             paused_automation_ids \
             FROM project_agent_configs WHERE project_id = ?1",
            [project_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, i64>(17)?,
                    r.get::<_, Option<String>>(18)?,
                    r.get::<_, Option<String>>(19)?,
                    r.get::<_, i64>(20)?,
                    r.get::<_, Option<String>>(21)?,
                    r.get::<_, Option<String>>(22)?,
                    r.get::<_, Option<String>>(23)?,
                ))
            },
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let Some((
        coord_thread,
        coord_name,
        model_sel,
        provider_opts,
        worker_routing,
        limits,
        capture_enabled,
        enabled,
        automation_id,
        revision,
        created_at,
        updated_at,
        disabled_at,
        goal,
        icon,
        coord_icon,
        coord_color,
        auto_memory,
        library_path,
        library_remote,
        library_push,
        paused_at,
        archived_at,
        paused_automation,
    )) = row
    else {
        return Ok(None);
    };
    let j = |v: Option<String>| -> Value {
        v.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null)
    };
    let parse_non_null = |raw: Option<String>| -> Option<Value> {
        raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|value| !value.is_null())
    };
    let coordinator_model_selection = match model_sel {
        Some(raw) => {
            let parsed: Value = serde_json::from_str(&raw).map_err(|_| {
                mapped_service_error(
                    "Failed to load project coordinator.",
                    err("invalid coordinator model selection"),
                )
            })?;
            crate::projects_provision::normalize_model_selection(&parsed).map_err(|error| {
                mapped_service_error("Failed to load project coordinator.", error)
            })?
        }
        None => {
            return Err(mapped_service_error(
                "Failed to load project coordinator.",
                err("missing coordinator model selection"),
            ))
        }
    };
    let paused_automation_ids = paused_automation
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_array)
        .unwrap_or_else(|| json!([]));
    let mut cfg = json!({
        "projectId": project_id,
        "coordinatorThreadId": coord_thread,
        "coordinatorName": coord_name,
        "coordinatorModelSelection": coordinator_model_selection,
        "limits": j(limits),
        "captureEnabled": capture_enabled == 1,
        "enabled": enabled == 1,
        "automationId": automation_id,
        "revision": revision,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "disabledAt": disabled_at,
        "autoMemoryEnabled": auto_memory == 1,
        "libraryPushOnChange": library_push == 1,
        "pausedAt": paused_at,
        "archivedAt": archived_at,
        "pausedAutomationIds": paused_automation_ids,
        "linkedProjectIds": linked_ids(conn, project_id),
    });
    let o = cfg.as_object_mut().unwrap();
    if let Some(v) = parse_non_null(provider_opts) {
        o.insert("coordinatorProviderOptions".into(), v);
    }
    if let Some(v) = parse_non_null(worker_routing) {
        o.insert("workerRouting".into(), v);
    }
    if let Some(v) = goal.filter(|s| !s.is_empty()) {
        o.insert("goal".into(), Value::String(v));
    }
    if let Some(v) = icon.filter(|s| !s.trim().is_empty()) {
        o.insert("icon".into(), Value::String(v.trim().to_string()));
    }
    if let Some(v) = coord_icon.filter(|s| !s.trim().is_empty()) {
        o.insert(
            "coordinatorIcon".into(),
            Value::String(v.trim().to_string()),
        );
    }
    if let Some(v) = coord_color.filter(|s| !s.trim().is_empty()) {
        o.insert(
            "coordinatorColor".into(),
            Value::String(v.trim().to_string()),
        );
    }
    if let Some(v) = library_path.filter(|s| !s.is_empty()) {
        o.insert("libraryPath".into(), Value::String(v));
    }
    if let Some(v) = library_remote.filter(|s| !s.is_empty()) {
        o.insert("libraryRemoteUrl".into(), Value::String(v));
    }
    Ok(Some(cfg))
}

fn goal_wire(row: &rusqlite::Row) -> Result<Value, rusqlite::Error> {
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "projectId": row.get::<_, String>(1)?,
        "objective": row.get::<_, String>(2)?,
        "authorizationSource": row.get::<_, String>(3)?,
        "scopeVersion": row.get::<_, i64>(4)?,
        "acceptanceCriteria": row.get::<_, Option<String>>(5)?,
        "limits": match row.get::<_, Option<String>>(6)? {
            Some(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
            None => Value::Null,
        },
        "status": row.get::<_, String>(7)?,
        "continuationCount": row.get::<_, i64>(8)?,
        "workerCreationCount": row.get::<_, i64>(9)?,
        "authorizedAt": row.get::<_, String>(10)?,
        "revision": row.get::<_, i64>(11)?,
        "createdAt": row.get::<_, String>(12)?,
        "updatedAt": row.get::<_, String>(13)?,
    }))
}

const GOAL_COLS: &str = "goal_id, project_id, objective, authorization_source, scope_version, \
     acceptance_criteria, limits_json, status, continuation_count, worker_creation_count, \
     authorized_at, revision, created_at, updated_at";

fn strip_ansi(s: &str) -> String {
    // \x1b\[[0-9;]*[A-Za-z]
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            let mut consumed = String::new();
            let mut done = false;
            while let Some(&n) = chars.peek() {
                if n.is_ascii_digit() || n == ';' {
                    consumed.push(n);
                    chars.next();
                } else {
                    if n.is_ascii_alphabetic() {
                        chars.next();
                        done = true;
                    }
                    break;
                }
            }
            if !done {
                out.push_str("\u{1b}[");
                out.push_str(&consumed);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn sanitize_digest_summary(summary: Option<String>) -> Option<String> {
    let s = summary?;
    let mut next = s.trim().to_string();
    if next.is_empty() {
        return None;
    }
    // GOAL_GATE_DIGEST_SENTENCES (simple literals, case-insensitive)
    for pat in [
        "Start a goal to begin bounded coordination.",
        "Assigned work starts only after a goal is started.",
        "No worker completion is confirmed.",
    ] {
        let lower = next.to_lowercase();
        let pat_l = pat.to_lowercase();
        while let Some(i) = lower.find(&pat_l) {
            next = format!("{}{}", &next[..i], &next[i + pat.len()..]);
            break;
        }
        let _ = lower;
    }
    // collapse whitespace, " ." → "."
    let mut collapsed = String::new();
    let mut prev_space = false;
    for c in next.chars() {
        if c.is_whitespace() {
            if !prev_space {
                collapsed.push(' ');
            }
            prev_space = true;
        } else {
            collapsed.push(c);
            prev_space = false;
        }
    }
    next = collapsed.replace(" .", ".").trim().to_string();
    if next == "Coordinator is configured." || next == "Coordinator is configured" {
        return Some("Coordinator is ready.".to_string());
    }
    if next.is_empty() {
        Some("Coordinator is ready.".to_string())
    } else {
        Some(next)
    }
}

fn query_hub_work_items(conn: &Connection, project_id: &str) -> Result<Vec<Value>, WsErr> {
    let mut stmt = conn
        .prepare(
            "SELECT work_item_id, state, worker_thread_id, revision, record_json \
             FROM project_agent_work_items WHERE project_id = ?1 ORDER BY sequence",
        )
        .map_err(|_| err("Failed to load hub work."))?;
    let rows = stmt
        .query_map([project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(|_| err("Failed to load hub work."))?;
    let mut items = Vec::new();
    for row in rows {
        let (work_item_id, state, worker_thread_id, revision, record_json) =
            row.map_err(|_| err("Failed to load hub work."))?;
        let record = serde_json::from_str::<Value>(&record_json)
            .map_err(|_| err("Failed to load hub work."))?;
        if !record.is_object() {
            return Err(err("Failed to load hub work."));
        }
        let mut item = json!({
            "id": work_item_id,
            "sourceThreadId": record.get("sourceThreadId").cloned().unwrap_or(Value::Null),
            "sourceMessageId": record.get("sourceMessageId").cloned().unwrap_or(Value::Null),
            "title": record.get("title").cloned().unwrap_or(Value::Null),
            "workerThreadId": worker_thread_id,
            "state": state,
            "queueReason": record.get("queueReason").cloned().unwrap_or(Value::Null),
            "resultSummary": record.get("resultSummary").cloned().unwrap_or(Value::Null),
            "progress": record.get("progress").cloned().unwrap_or(Value::Null),
            "revision": revision,
            "createdAt": record.get("createdAt").cloned().unwrap_or(Value::Null),
            "updatedAt": record.get("updatedAt").cloned().unwrap_or(Value::Null),
        });
        let obj = item.as_object_mut().unwrap();
        if let Some(task_key) = record.get("taskKey").filter(|v| !v.is_null()) {
            obj.insert("taskKey".into(), task_key.clone());
        }
        if let Some(reason) = record.get("routingReason").filter(|v| !v.is_null()) {
            obj.insert("routingReason".into(), reason.clone());
        }
        items.push(item);
    }
    Ok(items)
}

fn build_overview(
    conn: &Connection,
    project_id: &str,
    principal_kind: Option<&str>,
) -> Result<Value, WsErr> {
    let project_id = project_id.to_string();
    let cfg = config_wire(conn, &project_id)
        .map_err(|error| mapped_service_error("Failed to load project coordinator.", error))?;
    let links = linked_ids(conn, &project_id);
        let Some(config) = cfg else {
            return Ok(json!({
                "projectId": project_id,
                "configured": false,
                "config": null,
                "linkedProjectIds": links,
                "goal": null,
                "digest": null,
                "blockers": [],
                "recentOutcomes": [],
                "workers": [],
                "hubWorkItems": [],
                "coordinatorStatus": "unconfigured",
            }));
        };
        // active goal
        let goal = conn
            .query_row(
                &format!(
                    "SELECT {GOAL_COLS} FROM project_agent_goals WHERE project_id = ?1 \
                     AND status IN ('active','paused') ORDER BY updated_at DESC, goal_id DESC LIMIT 1"
                ),
                [&project_id],
                goal_wire,
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        // digest
        let digest = conn
            .query_row(
                "SELECT summary, focus_items_json, coverage_from_sequence, coverage_to_sequence, \
                 historical_coverage, summarized_thread_count, pending_thread_count, \
                 generation_state, generated_at, last_good_at, last_error \
                 FROM project_agent_digests WHERE project_id = ?1",
                [&project_id],
                |r| {
                    let mut le: Option<String> = r.get(10)?;
                    if let Some(e) = le.take() {
                        let cleaned = strip_ansi(&e).trim().to_string();
                        le = Some(if cleaned.chars().count() <= 2000 {
                            cleaned
                        } else {
                            let mut c: String = cleaned.chars().take(1999).collect();
                            c.push('\u{2026}');
                            c
                        });
                    }
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        le,
                    ))
                },
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let digest_val = match digest {
            None => Value::Null,
            Some((
                summary,
                focus,
                cov_from,
                cov_to,
                hist_cov,
                summarized,
                pending,
                gen_state,
                generated,
                last_good,
                last_error,
            )) => json!({
                "projectId": project_id,
                "summary": sanitize_digest_summary(Some(summary)).unwrap_or_default(),
                "focusItems": serde_json::from_str::<Value>(&focus).unwrap_or(json!([])),
                "coverageFromSequence": cov_from,
                "coverageToSequence": cov_to,
                "historicalCoverage": hist_cov,
                "summarizedThreadCount": summarized,
                "pendingThreadCount": pending,
                "generationState": gen_state,
                "generatedAt": generated,
                "lastGoodAt": last_good,
                "lastError": last_error,
            }),
        };
        let tasks = query_tasks(conn, &project_id, None, false, 100, None)?;
        let blockers: Vec<Value> = tasks
            .iter()
            .filter(|t| t["status"].as_str() == Some("blocked"))
            .map(|t| {
                json!({
                    "taskId": t["id"],
                    "title": t["title"],
                    "reason": t["acceptanceCriteria"].as_str().unwrap_or("Blocked"),
                })
            })
            .collect();
        let activity = query_activity(conn, &project_id, 8, None)?;
        // managed workers (wire = row aliases + needsYou bool)
        let mut workers = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT project_id, thread_id, batch_id, request_id, title, task_id, settled_at, \
             settle_outcome, waiting_since, stuck_kind, stuck_since, task_prompt, \
             recovery_episode, recovery_step, nudge_at, recoveries_used, needs_you, \
             needs_you_at, active_turn_origin, active_turn_command_id, result_summary, \
             result_at, created_at, updated_at \
             FROM project_agent_managed_workers WHERE project_id = ?1 \
             ORDER BY created_at ASC, thread_id ASC",
        ) {
            if let Ok(mut rows) = stmt.query([&project_id]) {
                while let Ok(Some(row)) = rows.next() {
                    workers.push(json!({
                        "projectId": sval(row, 0),
                        "threadId": sval(row, 1),
                        "batchId": sval(row, 2),
                        "requestId": sval(row, 3),
                        "title": sval(row, 4),
                        "taskId": sval(row, 5),
                        "settledAt": sval(row, 6),
                        "settleOutcome": sval(row, 7),
                        "waitingSince": sval(row, 8),
                        "stuckKind": sval(row, 9),
                        "stuckSince": sval(row, 10),
                        "taskPrompt": sval(row, 11),
                        "recoveryEpisode": sval(row, 12),
                        "recoveryStep": ival(row, 13),
                        "nudgeAt": sval(row, 14),
                        "recoveriesUsed": ival(row, 15),
                        "needsYou": bval(row, 16),
                        "needsYouAt": sval(row, 17),
                        "activeTurnOrigin": sval(row, 18),
                        "activeTurnCommandId": sval(row, 19),
                        "resultSummary": sval(row, 20),
                        "resultAt": sval(row, 21),
                        "createdAt": sval(row, 22),
                        "updatedAt": sval(row, 23),
                    }));
                }
            }
        }
        let hub_work_items = query_hub_work_items(conn, &project_id)?;
        let coord_thread = config["coordinatorThreadId"].as_str().map(str::to_string);
        let goal_status = goal
            .as_ref()
            .and_then(|g| g["status"].as_str().map(str::to_string));
        let ts = coord_thread.as_deref().and_then(|t| thread_state(conn, t));
        let config = mask_overview_config(config, principal_kind);
        Ok(json!({
            "projectId": project_id,
            "configured": true,
            "config": config,
            "linkedProjectIds": links,
            "goal": goal.unwrap_or(Value::Null),
            "digest": digest_val,
            "blockers": blockers,
            "recentOutcomes": activity,
            "workers": workers,
            "hubWorkItems": hub_work_items,
            "coordinatorStatus": coordinator_status(goal_status.as_deref(), ts),
        }))
}

fn mask_overview_config(mut config: Value, principal_kind: Option<&str>) -> Value {
    if principal_kind.is_some_and(|kind| kind != "user") {
        if let Some(object) = config.as_object_mut() {
            object.remove("libraryPath");
            object.remove("libraryRemoteUrl");
            object.remove("libraryPushOnChange");
        }
    }
    config
}

fn require_project_access(
    conn: &Connection,
    principal: &ProjectAgentThreadPrincipal,
    project_id: &str,
) -> Result<(), WsErr> {
    if principal.kind != "user" && principal.project_id != project_id {
        return Err(WsErr(
            "This thread cannot access another project's coordinator.".into(),
            Some("forbidden"),
        ));
    }
    require_hub_project(conn, project_id)
}

fn get_overview(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    with_state_copy("Failed to load project overview.", move |conn| {
        build_overview(conn, &project_id, None)
    })
}

pub(crate) fn get_overview_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let copy = open_state_copy().ok_or_else(|| err("Failed to load project overview."))?;
    let conn = &copy.conn;
    let principal = resolve_project_agent_thread_principal(conn, caller_thread)?;
    let project_id = trimmed_tool_input(args, "projectId", usize::MAX, true)?
        .unwrap_or_default();
    require_project_access(conn, &principal, &project_id)?;
    build_overview(conn, &project_id, Some(principal.kind.as_str()))
}

// ---- write methods (state writes gated on SYNARA_NO_UPSTREAM via open_state_rw) ----

fn goal_row(row: &rusqlite::Row) -> Result<Value, rusqlite::Error> {
    goal_wire(row)
}

fn get_goal(conn: &Connection, goal_id: &str) -> Result<Option<Value>, WsErr> {
    conn.query_row(
        &format!("SELECT {GOAL_COLS} FROM project_agent_goals WHERE goal_id = ?1"),
        [goal_id],
        goal_row,
    )
    .optional()
    .map_err(|e| err(e.to_string()))
}

fn get_active_goal(conn: &Connection, project_id: &str) -> Result<Option<Value>, WsErr> {
    conn.query_row(
        &format!(
            "SELECT {GOAL_COLS} FROM project_agent_goals WHERE project_id = ?1 \
             AND status IN ('active','paused') ORDER BY updated_at DESC, goal_id DESC LIMIT 1"
        ),
        [project_id],
        goal_row,
    )
    .optional()
    .map_err(|e| err(e.to_string()))
}

// ---- synara_project_context (buildContextPacket) ----

const PROJECT_BOT_PLAYBOOK_PATH: &str = "docs/project-bot.md";
const PROJECT_AGENT_CONTEXT_BUDGET_CHARS: usize = 32_000;
const CONTEXT_TRUNCATION_MARKER: &str = "\n\n[truncated]";

/// Length of a string the way JavaScript `.length` counts it (UTF-16 code
/// units, not bytes or scalar values). The upstream context budget is
/// expressed in these units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Longest prefix of `text` no longer than `max_units` UTF-16 code units that
/// also ends on a char boundary.
fn truncate_to_utf16_units(text: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            return &text[..index];
        }
        units += width;
    }
    text
}

/// Mirror of `truncateToContextBudget` from `@synara/shared/projectAgent`.
/// Returns the rendered packet together with its character count.
fn truncate_to_context_budget(sections: &[(String, String)], budget: usize) -> (String, usize) {
    let full = sections
        .iter()
        .map(|(label, text)| format!("## {label}\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let full_len = utf16_len(&full);
    if full_len <= budget {
        return (full, full_len);
    }
    let keep = budget.saturating_sub(utf16_len(CONTEXT_TRUNCATION_MARKER));
    let packet = format!("{}{}", truncate_to_utf16_units(&full, keep), CONTEXT_TRUNCATION_MARKER);
    let character_count = utf16_len(&packet).min(budget);
    (packet, character_count)
}

/// Latest revision content for a logical path, or `None` when it does not
/// exist. Mirrors `ProjectAgentRepository.readDocumentRevision`.
fn latest_document_content(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT content FROM project_agent_documents \
         WHERE project_id = ?1 AND logical_path = ?2 ORDER BY revision DESC LIMIT 1",
        rusqlite::params![project_id, logical_path],
        |row| row.get::<_, String>(0),
    )
    .optional()
}

fn build_context_packet(
    conn: &Connection,
    project_id: &str,
    thread_id: &str,
) -> Result<Value, WsErr> {
    // Any agent thread must not read another hub's goal, instructions, or
    // tasks: resolve the caller and require access to this project.
    let principal = resolve_project_agent_thread_principal(conn, thread_id)?;
    require_project_access(conn, &principal, project_id)?;
    require_config_exists(conn, project_id)?;
    let goal = get_active_goal(conn, project_id).map_err(|_| err("Failed to load project goal."))?;
    let instructions = latest_document_content(conn, project_id, "instructions.md")
        .map_err(|_| err("Failed to load instructions."))?
        .unwrap_or_default();
    let decisions = latest_document_content(conn, project_id, "decisions.md")
        .map_err(|_| err("Failed to load decisions."))?
        .unwrap_or_default();
    let playbook = latest_document_content(conn, project_id, PROJECT_BOT_PLAYBOOK_PATH)
        .map_err(|_| err("Failed to load project bot playbook."))?
        .unwrap_or_else(|| PROJECT_BOT_PLAYBOOK.to_string());
    let tasks = query_tasks(conn, project_id, None, false, 40, None)
        .map_err(|_| err("Failed to load tasks for context."))?;
    let historical_coverage = conn
        .query_row(
            "SELECT historical_coverage FROM project_agent_digests WHERE project_id = ?1",
            [project_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| err("Failed to load digest coverage."))?
        .unwrap_or_else(|| "none".to_string());
    let goal_text = goal
        .as_ref()
        .and_then(|g| g["objective"].as_str())
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "None. Only create a goal if the user asked for one.".to_string());
    let tasks_text = tasks
        .iter()
        .map(|task| {
            format!(
                "- {} {}",
                task["status"].as_str().unwrap_or_default(),
                task["title"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let sections = vec![
        ("Watch".to_string(), PROJECT_BOT_WATCH_RULES.to_string()),
        ("Goal".to_string(), goal_text),
        ("Instructions".to_string(), instructions.clone()),
        ("Decisions".to_string(), decisions.clone()),
        ("Playbook".to_string(), playbook),
        ("Tasks".to_string(), tasks_text),
    ];
    let (_, character_count) =
        truncate_to_context_budget(&sections, PROJECT_AGENT_CONTEXT_BUDGET_CHARS);
    Ok(json!({
        "projectId": project_id,
        "goal": goal.unwrap_or(Value::Null),
        "instructions": instructions,
        "relevantDecisions": decisions,
        "tasks": tasks,
        "documentReferences": [
            "instructions.md",
            "decisions.md",
            "overview.md",
            PROJECT_BOT_PLAYBOOK_PATH,
        ],
        "historicalCoverage": historical_coverage,
        "characterCount": character_count,
    }))
}

pub(crate) fn context_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let copy = open_state_copy().ok_or_else(|| err("Failed to load project context."))?;
    let conn = &copy.conn;
    let project_id = trimmed_tool_input(args, "projectId", usize::MAX, true)?.unwrap_or_default();
    build_context_packet(conn, &project_id, caller_thread)
}

fn save_goal(conn: &Connection, g: &Value, expected_revision: Option<i64>) -> Result<(), WsErr> {
    let cols = "goal_id, project_id, objective, authorization_source, scope_version, \
                acceptance_criteria, limits_json, status, continuation_count, \
                worker_creation_count, authorized_at, revision, created_at, updated_at";
    let params = rusqlite::params![
        g["id"].as_str(),
        g["projectId"].as_str(),
        g["objective"].as_str(),
        g["authorizationSource"].as_str(),
        g["scopeVersion"].as_i64().unwrap_or(1),
        g["acceptanceCriteria"].as_str(),
        g["limits"].to_string(),
        g["status"].as_str(),
        g["continuationCount"].as_i64().unwrap_or(0),
        g["workerCreationCount"].as_i64().unwrap_or(0),
        g["authorizedAt"].as_str(),
        g["revision"].as_i64().unwrap_or(1),
        g["createdAt"].as_str(),
        g["updatedAt"].as_str(),
    ];
    if expected_revision.is_none() {
        conn.execute(
            &format!("INSERT INTO project_agent_goals ({cols}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)"),
            params,
        )
        .map_err(|e| err(e.to_string()))?;
        return Ok(());
    }
    let changed = conn
        .execute(
            &format!("UPDATE project_agent_goals SET ({cols}) = (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14) WHERE goal_id = ?1 AND revision = ?15"),
            rusqlite::params![
                g["id"].as_str(),
                g["projectId"].as_str(),
                g["objective"].as_str(),
                g["authorizationSource"].as_str(),
                g["scopeVersion"].as_i64().unwrap_or(1),
                g["acceptanceCriteria"].as_str(),
                g["limits"].to_string(),
                g["status"].as_str(),
                g["continuationCount"].as_i64().unwrap_or(0),
                g["workerCreationCount"].as_i64().unwrap_or(0),
                g["authorizedAt"].as_str(),
                g["revision"].as_i64().unwrap_or(1),
                g["createdAt"].as_str(),
                g["updatedAt"].as_str(),
                expected_revision.unwrap_or(0),
            ],
        )
        .map_err(|e| err(e.to_string()))?;
    if changed != 1 {
        return Err(WsErr("revision mismatch".into(), None));
    }
    Ok(())
}

fn get_task(conn: &Connection, task_id: &str) -> Result<Option<Value>, WsErr> {
    conn.query_row(
        "SELECT task_id, project_id, goal_id, title, description, acceptance_criteria, \
         status, assigned_thread_id, repair_count, archived_at, revision, created_at, updated_at \
         FROM project_agent_tasks WHERE task_id = ?1",
        [task_id],
        |row| {
            task_row(conn, row).map_err(|e| {
                rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    e.0,
                )))
            })
        },
    )
    .optional()
    .map_err(|e| err(e.to_string()))
}

fn save_task(conn: &Connection, t: &Value, expected_revision: Option<i64>) -> Result<(), WsErr> {
    if expected_revision.is_none() {
        conn.execute(
            "INSERT INTO project_agent_tasks (task_id, project_id, goal_id, title, description, \
             acceptance_criteria, status, assigned_thread_id, repair_count, archived_at, revision, \
             created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            rusqlite::params![
                t["id"].as_str(),
                t["projectId"].as_str(),
                t["goalId"].as_str(),
                t["title"].as_str(),
                t["description"].as_str(),
                t["acceptanceCriteria"].as_str(),
                t["status"].as_str(),
                t["assignedThreadId"].as_str(),
                t["repairCount"].as_i64().unwrap_or(0),
                t["archivedAt"].as_str(),
                t["revision"].as_i64().unwrap_or(1),
                t["createdAt"].as_str(),
                t["updatedAt"].as_str(),
            ],
        )
        .map_err(|e| err(e.to_string()))?;
    } else {
        let changed = conn
            .execute(
                "UPDATE project_agent_tasks SET goal_id=?3, title=?4, description=?5, \
                 acceptance_criteria=?6, status=?7, assigned_thread_id=?8, repair_count=?9, \
                 archived_at=?10, revision=?11, updated_at=?13 \
                 WHERE task_id=?1 AND project_id=?2 AND revision=?14",
                rusqlite::params![
                    t["id"].as_str(),
                    t["projectId"].as_str(),
                    t["goalId"].as_str(),
                    t["title"].as_str(),
                    t["description"].as_str(),
                    t["acceptanceCriteria"].as_str(),
                    t["status"].as_str(),
                    t["assignedThreadId"].as_str(),
                    t["repairCount"].as_i64().unwrap_or(0),
                    t["archivedAt"].as_str(),
                    t["revision"].as_i64().unwrap_or(1),
                    t["createdAt"].as_str(),
                    t["updatedAt"].as_str(),
                    expected_revision.unwrap_or(0),
                ],
            )
            .map_err(|e| err(e.to_string()))?;
        if changed != 1 {
            return Err(WsErr("revision mismatch".into(), None));
        }
    }
    let task_id = t["id"].as_str().unwrap_or_default();
    let project_id = t["projectId"].as_str().unwrap_or_default();
    conn.execute(
        "DELETE FROM project_agent_task_dependencies WHERE task_id = ?1",
        [task_id],
    )
    .map_err(|e| err(e.to_string()))?;
    if let Some(deps) = t["dependsOnTaskIds"].as_array() {
        for d in deps {
            conn.execute(
                "INSERT INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id) \
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![task_id, d.as_str(), project_id],
            )
            .map_err(|e| err(e.to_string()))?;
        }
    }
    Ok(())
}

fn task_edges(conn: &Connection, project_id: &str) -> Result<Vec<(String, String)>, WsErr> {
    let mut stmt = conn
        .prepare("SELECT task_id, depends_on_task_id FROM project_agent_task_dependencies WHERE project_id = ?1")
        .map_err(|e| err(e.to_string()))?;
    let rows = stmt
        .query_map([project_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| err(e.to_string()))?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

fn deps_cycle(task_id: &str, deps: &[String], edges: &[(String, String)]) -> bool {
    use std::collections::HashMap;
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for (t, d) in edges {
        adj.entry(t.as_str()).or_default().push(d.as_str());
    }
    adj.insert(task_id, deps.iter().map(String::as_str).collect());
    fn visit<'a>(
        node: &'a str,
        adj: &HashMap<&'a str, Vec<&'a str>>,
        visiting: &mut std::collections::HashSet<&'a str>,
        visited: &mut std::collections::HashSet<&'a str>,
    ) -> bool {
        if visiting.contains(node) {
            return true;
        }
        if visited.contains(node) {
            return false;
        }
        visiting.insert(node);
        if let Some(next) = adj.get(node) {
            for n in next {
                if visit(n, adj, visiting, visited) {
                    return true;
                }
            }
        }
        visiting.remove(node);
        visited.insert(node);
        false
    }
    visit(
        task_id,
        &adj,
        &mut std::collections::HashSet::new(),
        &mut std::collections::HashSet::new(),
    )
}

fn append_activity(
    conn: &Connection,
    project_id: &str,
    kind: &str,
    actor_kind: &str,
    actor_thread_id: Option<&str>,
    goal_id: Option<&str>,
    task_id: Option<&str>,
    summary: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    append_activity_with_source(
        conn,
        project_id,
        kind,
        actor_kind,
        actor_thread_id,
        goal_id,
        task_id,
        None,
        summary,
        created_at,
    )
}

fn append_activity_with_source(
    conn: &Connection,
    project_id: &str,
    kind: &str,
    actor_kind: &str,
    actor_thread_id: Option<&str>,
    goal_id: Option<&str>,
    task_id: Option<&str>,
    source: Option<Value>,
    summary: &str,
    created_at: &str,
) -> Result<(), WsErr> {
    conn.execute(
        "INSERT INTO project_agent_activity \
         (activity_id, project_id, sequence, kind, actor_kind, actor_thread_id, goal_id, task_id, \
          source_json, summary, created_at) \
         SELECT ?1, ?2, COALESCE((SELECT MAX(sequence) FROM project_agent_activity \
            WHERE project_id = ?2), 0) + 1, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10",
        rusqlite::params![
            crate::orchestration_engine::uuid_v4(),
            project_id,
            kind,
            actor_kind,
            actor_thread_id,
            goal_id,
            task_id,
            source.unwrap_or(Value::Null).to_string(),
            summary,
            created_at,
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    Ok(())
}

fn replay_receipt(conn: &Connection, request_id: &str, project_id: &str) -> Option<Value> {
    conn.query_row(
        "SELECT result_json FROM project_agent_receipts WHERE request_id = ?1 AND project_id = ?2",
        rusqlite::params![request_id, project_id],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|s| serde_json::from_str(&s).ok())
}

fn save_receipt_row(
    conn: &Connection,
    request_id: &str,
    project_id: &str,
    operation: &str,
    result: &Value,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO project_agent_receipts (request_id, project_id, operation, result_json, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (request_id) DO NOTHING",
        rusqlite::params![
            request_id,
            project_id,
            operation,
            result.to_string(),
            crate::todo::iso_now_ms()
        ],
    )
}

fn store_receipt(
    conn: &Connection,
    request_id: &str,
    project_id: &str,
    operation: &str,
    result: &Value,
) {
    let _ = save_receipt_row(conn, request_id, project_id, operation, result);
}

fn replay_task_receipt(
    conn: &Connection,
    request_id: &str,
    project_id: &str,
) -> Result<Option<Value>, WsErr> {
    let raw = conn
        .query_row(
            "SELECT result_json FROM project_agent_receipts WHERE request_id = ?1 AND project_id = ?2",
            rusqlite::params![request_id, project_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| WsErr("Failed to load request receipt.".into(), Some("invalid")))?;
    match raw {
        None => Ok(None),
        Some(json_text) => serde_json::from_str::<Value>(&json_text)
            .map(Some)
            .map_err(|_| WsErr("Failed to load request receipt.".into(), Some("invalid"))),
    }
}

fn resolve_group_coordinator_project(
    conn: &Connection,
    project_id: &str,
) -> Result<String, WsErr> {
    let shell = conn
        .query_row(
            "SELECT kind, title, workspace_root FROM projection_projects \
             WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| mapped_service_error("Failed to load project.", err(error.to_string())))?;
    let Some((kind, title, wroot)) = shell else {
        return Err(WsErr(
            format!("Project \"{project_id}\" was not found."),
            Some("not-found"),
        ));
    };
    if !is_group_coordinator_host(kind.as_deref(), wroot.as_deref()) {
        return Err(WsErr(
            "The coordinator is only available on hubs.".into(),
            Some("forbidden"),
        ));
    }
    Ok(title)
}

fn require_hub_project(conn: &Connection, project_id: &str) -> Result<(), WsErr> {
    let shell = conn
        .query_row(
            "SELECT kind, workspace_root FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|error| mapped_service_error("Failed to load project.", err(error.to_string())))?;
    let Some((kind, wroot)) = shell else {
        return Err(WsErr(
            format!("Project \"{project_id}\" was not found."),
            Some("not-found"),
        ));
    };
    if !is_group_coordinator_host(kind.as_deref(), wroot.as_deref()) {
        return Err(WsErr(
            "The coordinator is only available on hubs.".into(),
            Some("forbidden"),
        ));
    }
    Ok(())
}

fn require_config_exists(conn: &Connection, project_id: &str) -> Result<(), WsErr> {
    let exists: bool = conn
        .query_row(
            "SELECT COUNT(1) FROM project_agent_configs WHERE project_id = ?1",
            [project_id],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n > 0)
        .unwrap_or(false);
    if !exists {
        return Err(err("Project Coordinator is not configured."));
    }
    Ok(())
}

#[derive(Clone)]
struct CreateTaskInput {
    request_id: String,
    project_id: String,
    goal_id: String,
    title: String,
    description: Option<String>,
    acceptance_criteria: Option<String>,
    depends_on_task_ids: Vec<String>,
}

fn create_task_required_string(
    payload: &Value,
    key: &str,
    max_chars: Option<usize>,
) -> Result<String, WsErr> {
    let Some(raw) = payload.get(key).and_then(Value::as_str) else {
        return Err(err(format!("Invalid tool input: {key}")));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || max_chars.is_some_and(|max| trimmed.chars().count() > max) {
        return Err(err(format!("Invalid tool input: {key}")));
    }
    Ok(trimmed.to_string())
}

fn create_task_optional_string(
    payload: &Value,
    key: &str,
    max_chars: usize,
) -> Result<Option<String>, WsErr> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::String(raw)) if raw.chars().count() <= max_chars => Ok(Some(raw.clone())),
        Some(_) => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn parse_create_task_input(payload: &Value) -> Result<CreateTaskInput, WsErr> {
    let request_id = create_task_required_string(payload, "requestId", Some(256))?;
    let project_id = create_task_required_string(payload, "projectId", None)?;
    let goal_id = create_task_required_string(payload, "goalId", None)?;
    let title = create_task_required_string(payload, "title", Some(240))?;
    let description = create_task_optional_string(payload, "description", 16_000)?;
    let acceptance_criteria =
        create_task_optional_string(payload, "acceptanceCriteria", 16_000)?;
    let depends_on_task_ids = match payload.get("dependsOnTaskIds") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut deps = Vec::with_capacity(items.len());
            for item in items {
                let Some(raw) = item.as_str() else {
                    return Err(err("Invalid tool input: dependsOnTaskIds"));
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(err("Invalid tool input: dependsOnTaskIds"));
                }
                deps.push(trimmed.to_string());
            }
            deps
        }
        Some(_) => return Err(err("Invalid tool input: dependsOnTaskIds")),
    };
    Ok(CreateTaskInput {
        request_id,
        project_id,
        goal_id,
        title,
        description,
        acceptance_criteria,
        depends_on_task_ids,
    })
}

fn can_accept_task(principal: &ProjectAgentThreadPrincipal, project_id: &str) -> bool {
    principal.kind == "user"
        || (principal.kind == "coordinator" && principal.project_id == project_id)
}

fn create_task_with_principal(
    conn: &Connection,
    input: &CreateTaskInput,
    principal: &ProjectAgentThreadPrincipal,
    principal_thread_id: Option<&str>,
) -> Result<Value, WsErr> {
    require_project_access(conn, principal, &input.project_id)?;
    if !can_accept_task(principal, &input.project_id) && principal.kind != "coordinator" {
        return Err(WsErr(
            "Workers cannot create tasks.".into(),
            Some("forbidden"),
        ));
    }
    if let Some(existing) = replay_task_receipt(conn, &input.request_id, &input.project_id)? {
        return Ok(existing);
    }
    let goal = get_goal(conn, &input.goal_id)
        .map_err(|_| WsErr("Failed to load project goal.".into(), Some("invalid")))?
        .ok_or_else(|| WsErr("Goal was not found.".into(), Some("not-found")))?;
    if goal["projectId"].as_str() != Some(input.project_id.as_str()) {
        return Err(WsErr(
            "Goal does not belong to this project.".into(),
            Some("forbidden"),
        ));
    }
    if goal["status"].as_str() != Some("active") {
        return Err(WsErr(
            "Tasks can only be created for an active goal.".into(),
            Some("invalid"),
        ));
    }
    let edges = task_edges(conn, &input.project_id)
        .map_err(|_| WsErr("Failed to load task dependencies.".into(), Some("invalid")))?;
    let task_id = crate::orchestration_engine::uuid_v4();
    if deps_cycle(&task_id, &input.depends_on_task_ids, &edges) {
        return Err(WsErr(
            "Task dependencies cannot form a cycle.".into(),
            Some("cycle"),
        ));
    }
    let mut all_done = true;
    for dependency_id in &input.depends_on_task_ids {
        let dependency = get_task(conn, dependency_id)
            .map_err(|_| WsErr("Failed to load task dependency.".into(), Some("invalid")))?;
        match dependency {
            Some(task)
                if task["projectId"].as_str() == Some(input.project_id.as_str()) =>
            {
                if task["status"].as_str() != Some("done") {
                    all_done = false;
                }
            }
            _ => {
                return Err(WsErr(
                    "Task dependencies must belong to the same project.".into(),
                    Some("invalid"),
                ))
            }
        }
    }
    let project_id = input.project_id.clone();
    let goal_id = input.goal_id.clone();
    let title = input.title.clone();
    let description = input.description.clone();
    let criteria = input.acceptance_criteria.clone();
    let deps = input.depends_on_task_ids.clone();
    let now = crate::todo::iso_now_ms();
    let task = json!({
        "id": task_id,
        "projectId": project_id,
        "goalId": goal_id,
        "title": title,
        "description": description.map(Value::String).unwrap_or(Value::Null),
        "acceptanceCriteria": criteria.map(Value::String).unwrap_or(Value::Null),
        "status": if deps.is_empty() || all_done { "ready" } else { "planned" },
        "dependsOnTaskIds": deps,
        "assignedThreadId": null,
        "repairCount": 0,
        "archivedAt": null,
        "revision": 1,
        "createdAt": now,
        "updatedAt": now,
    });
    save_task(conn, &task, None)
        .map_err(|_| WsErr("Failed to create project task.".into(), Some("invalid")))?;
    let actor_kind = if principal.kind == "user" {
        "user"
    } else {
        "coordinator"
    };
    let actor_thread_id = if principal.kind == "user" {
        None
    } else {
        principal_thread_id
    };
    append_activity(
        conn,
        &project_id,
        "task-created",
        actor_kind,
        actor_thread_id,
        Some(&goal_id),
        Some(task["id"].as_str().unwrap_or_default()),
        &format!("Created task: {title}"),
        &now,
    )
    .map_err(|_| WsErr("Failed to record project activity.".into(), Some("invalid")))?;
    save_receipt_row(conn, &input.request_id, &input.project_id, "createTask", &task)
        .map_err(|_| WsErr("Failed to persist request receipt.".into(), Some("invalid")))?;
    Ok(task)
}

fn create_task(payload: &Value) -> Result<Value, WsErr> {
    let input = parse_create_task_input(payload)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to create project task."))?;
    let principal = ProjectAgentThreadPrincipal {
        kind: "user".to_string(),
        project_id: String::new(),
        task_id: None,
    };
    create_task_with_principal(&conn, &input, &principal, None)
}

#[derive(Clone)]
struct UpdateTaskInput {
    request_id: String,
    project_id: String,
    task_id: String,
    expected_revision: i64,
    title: Option<String>,
    description: Option<Option<String>>,
    acceptance_criteria: Option<Option<String>>,
    status: Option<String>,
    depends_on_task_ids: Option<Vec<String>>,
    archived: Option<bool>,
    accept: Option<bool>,
}

fn update_task_optional_nullable_string(
    payload: &Value,
    key: &str,
    max_chars: usize,
) -> Result<Option<Option<String>>, WsErr> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(raw)) if raw.chars().count() <= max_chars => {
            Ok(Some(Some(raw.clone())))
        }
        Some(_) => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn parse_update_task_input(payload: &Value) -> Result<UpdateTaskInput, WsErr> {
    let request_id = create_task_required_string(payload, "requestId", Some(256))?;
    let project_id = create_task_required_string(payload, "projectId", None)?;
    let task_id = create_task_required_string(payload, "taskId", None)?;
    let expected_revision = match payload.get("expectedRevision") {
        Some(Value::Number(number)) => {
            let value = number.as_i64().or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite() && value.fract() == 0.0)
                    .and_then(|value| {
                        (value >= i64::MIN as f64 && value <= i64::MAX as f64)
                            .then_some(value as i64)
                    })
            });
            match value {
                Some(value) if value >= 0 => value,
                _ => return Err(err("Invalid tool input: expectedRevision")),
            }
        }
        _ => return Err(err("Invalid tool input: expectedRevision")),
    };
    let title = match payload.get("title") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 240 {
                return Err(err("Invalid tool input: title"));
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err(err("Invalid tool input: title")),
    };
    let description = update_task_optional_nullable_string(payload, "description", 16_000)?;
    let acceptance_criteria =
        update_task_optional_nullable_string(payload, "acceptanceCriteria", 16_000)?;
    let status = match payload.get("status") {
        None => None,
        Some(Value::String(raw))
            if matches!(
                raw.as_str(),
                "planned" | "ready" | "running" | "review" | "done" | "blocked" | "cancelled"
            ) =>
        {
            Some(raw.clone())
        }
        Some(_) => return Err(err("Invalid tool input: status")),
    };
    let depends_on_task_ids = match payload.get("dependsOnTaskIds") {
        None => None,
        Some(Value::Array(items)) => {
            let mut deps = Vec::with_capacity(items.len());
            for item in items {
                let Some(raw) = item.as_str() else {
                    return Err(err("Invalid tool input: dependsOnTaskIds"));
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(err("Invalid tool input: dependsOnTaskIds"));
                }
                deps.push(trimmed.to_string());
            }
            Some(deps)
        }
        Some(_) => return Err(err("Invalid tool input: dependsOnTaskIds")),
    };
    let archived = match payload.get("archived") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err(err("Invalid tool input: archived")),
    };
    let accept = match payload.get("accept") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => return Err(err("Invalid tool input: accept")),
    };
    Ok(UpdateTaskInput {
        request_id,
        project_id,
        task_id,
        expected_revision,
        title,
        description,
        acceptance_criteria,
        status,
        depends_on_task_ids,
        archived,
        accept,
    })
}

fn revision_conflict_error() -> WsErr {
    WsErr(
        "This project record changed. Reload and retry with the latest revision.".into(),
        Some("conflict"),
    )
}

fn is_revision_mismatch(error: &WsErr) -> bool {
    error.0.contains("revision mismatch")
}

fn unblock_dependents(
    conn: &Connection,
    project_id: &str,
    accepted_task_id: &str,
) -> Result<(), WsErr> {
    let tasks = query_tasks(conn, project_id, None, false, 100, None)
        .map_err(|_| WsErr("Failed to load dependent tasks.".into(), Some("invalid")))?;
    for task in &tasks {
        let status = task["status"].as_str().unwrap_or_default();
        if status != "planned" && status != "blocked" {
            continue;
        }
        let deps: Vec<String> = task["dependsOnTaskIds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !deps.iter().any(|dep| dep == accepted_task_id) {
            continue;
        }
        let mut ready = true;
        for dep in &deps {
            let prerequisite = get_task(conn, dep)
                .map_err(|_| WsErr("Failed to load prerequisite task.".into(), Some("invalid")))?;
            if !prerequisite.is_some_and(|task| task["status"].as_str() == Some("done")) {
                ready = false;
            }
        }
        if !ready {
            continue;
        }
        let now = crate::todo::iso_now_ms();
        let mut dep_task = task.clone();
        {
            let object = dep_task.as_object_mut().unwrap();
            object.insert("status".into(), Value::String("ready".into()));
            object.insert(
                "revision".into(),
                json!(task["revision"].as_i64().unwrap_or(0) + 1),
            );
            object.insert("updatedAt".into(), Value::String(now));
        }
        save_task(
            conn,
            &dep_task,
            Some(task["revision"].as_i64().unwrap_or(0)),
        )
        .map_err(|error| {
            if is_revision_mismatch(&error) {
                revision_conflict_error()
            } else {
                WsErr(
                    "Failed to unblock dependent task.".into(),
                    Some("invalid"),
                )
            }
        })?;
    }
    Ok(())
}

fn update_task_with_principal(
    conn: &Connection,
    input: &UpdateTaskInput,
    principal: &ProjectAgentThreadPrincipal,
    principal_thread_id: Option<&str>,
) -> Result<Value, WsErr> {
    require_project_access(conn, principal, &input.project_id)?;
    if let Some(existing) = replay_task_receipt(conn, &input.request_id, &input.project_id)? {
        return Ok(existing);
    }
    let current = get_task(conn, &input.task_id)
        .map_err(|_| WsErr("Failed to load project task.".into(), Some("invalid")))?
        .ok_or_else(|| WsErr("Task was not found.".into(), Some("not-found")))?;
    if current["projectId"].as_str() != Some(input.project_id.as_str()) {
        return Err(WsErr(
            "Task does not belong to this project.".into(),
            Some("forbidden"),
        ));
    }
    if principal.kind == "worker"
        && principal.task_id.as_deref() != current["id"].as_str()
    {
        return Err(WsErr(
            "A worker can only update the task it was assigned.".into(),
            Some("forbidden"),
        ));
    }
    let wants_accept = input.accept == Some(true) || input.status.as_deref() == Some("done");
    if wants_accept {
        if !can_accept_task(principal, &input.project_id) {
            let message = if principal.kind == "worker" {
                "A finished provider turn updates an attempt. It cannot mark a task done."
            } else {
                "A worker cannot mark a task accepted. Acceptance requires the coordinator or user."
            };
            return Err(WsErr(message.into(), Some("forbidden")));
        }
        let status = current["status"].as_str().unwrap_or_default();
        if status != "review" && status != "ready" && status != "running" {
            return Err(WsErr(
                "Only reviewed work can be accepted against recorded evidence.".into(),
                Some("invalid"),
            ));
        }
        let evidence_count: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM project_agent_evidence WHERE task_id = ?1",
                [&input.task_id],
                |row| row.get(0),
            )
            .map_err(|_| WsErr("Failed to load task evidence.".into(), Some("invalid")))?;
        if evidence_count == 0 {
            return Err(WsErr(
                "Acceptance requires recorded evidence.".into(),
                Some("invalid"),
            ));
        }
    }
    let depends_on_task_ids: Vec<String> = match &input.depends_on_task_ids {
        Some(deps) => {
            let edges = task_edges(conn, &input.project_id)
                .map_err(|_| WsErr("Failed to load task dependencies.".into(), Some("invalid")))?;
            if deps_cycle(&input.task_id, deps, &edges) {
                return Err(WsErr(
                    "Task dependencies cannot form a cycle.".into(),
                    Some("cycle"),
                ));
            }
            for dependency_id in deps {
                match get_task(conn, dependency_id)
                    .map_err(|_| WsErr("Failed to load a task dependency.".into(), Some("invalid")))?
                {
                    Some(task)
                        if task["projectId"].as_str() == Some(input.project_id.as_str()) => {}
                    _ => {
                        return Err(WsErr(
                            "Task dependencies must belong to the same project.".into(),
                            Some("invalid"),
                        ))
                    }
                }
            }
            deps.clone()
        }
        None => current["dependsOnTaskIds"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let next_status = if wants_accept {
        "done".to_string()
    } else {
        input.status.clone().unwrap_or_else(|| {
            current["status"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
    };
    let now = crate::todo::iso_now_ms();
    let mut updated = current.clone();
    {
        let object = updated.as_object_mut().unwrap();
        if let Some(title) = &input.title {
            object.insert("title".into(), Value::String(title.clone()));
        }
        match &input.description {
            None => {}
            Some(None) => {
                object.insert("description".into(), Value::Null);
            }
            Some(Some(description)) => {
                object.insert(
                    "description".into(),
                    Value::String(description.clone()),
                );
            }
        }
        match &input.acceptance_criteria {
            None => {}
            Some(None) => {
                object.insert("acceptanceCriteria".into(), Value::Null);
            }
            Some(Some(criteria)) => {
                object.insert(
                    "acceptanceCriteria".into(),
                    Value::String(criteria.clone()),
                );
            }
        }
        object.insert("status".into(), Value::String(next_status));
        object.insert("dependsOnTaskIds".into(), json!(depends_on_task_ids));
        if let Some(archived) = input.archived {
            object.insert(
                "archivedAt".into(),
                if archived {
                    if current["archivedAt"].is_string() {
                        current["archivedAt"].clone()
                    } else {
                        Value::String(now.clone())
                    }
                } else {
                    Value::Null
                },
            );
        }
        object.insert(
            "revision".into(),
            json!(current["revision"].as_i64().unwrap_or(0) + 1),
        );
        object.insert("updatedAt".into(), Value::String(now.clone()));
    }
    save_task(conn, &updated, Some(input.expected_revision)).map_err(|error| {
        if is_revision_mismatch(&error) {
            revision_conflict_error()
        } else {
            WsErr("Failed to update project task.".into(), Some("invalid"))
        }
    })?;
    if wants_accept {
        unblock_dependents(conn, &input.project_id, &input.task_id)?;
    }
    let actor_kind = match principal.kind.as_str() {
        "worker" => "worker",
        "coordinator" => "coordinator",
        _ => "user",
    };
    let actor_thread_id = if principal.kind == "user" {
        None
    } else {
        principal_thread_id
    };
    let kind = if wants_accept {
        "task-accepted"
    } else {
        "task-updated"
    };
    let summary = if wants_accept {
        format!(
            "Accepted task: {}",
            updated["title"].as_str().unwrap_or_default()
        )
    } else {
        format!(
            "Updated task: {}",
            updated["title"].as_str().unwrap_or_default()
        )
    };
    append_activity(
        conn,
        &input.project_id,
        kind,
        actor_kind,
        actor_thread_id,
        updated["goalId"].as_str(),
        Some(&input.task_id),
        &summary,
        updated["updatedAt"].as_str().unwrap_or(now.as_str()),
    )
    .map_err(|_| WsErr("Failed to record project activity.".into(), Some("invalid")))?;
    save_receipt_row(
        conn,
        &input.request_id,
        &input.project_id,
        "updateTask",
        &updated,
    )
    .map_err(|_| WsErr("Failed to persist request receipt.".into(), Some("invalid")))?;
    Ok(updated)
}

fn update_task(payload: &Value) -> Result<Value, WsErr> {
    let input = parse_update_task_input(payload)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to update project task."))?;
    let principal = ProjectAgentThreadPrincipal {
        kind: "user".to_string(),
        project_id: String::new(),
        task_id: None,
    };
    update_task_with_principal(&conn, &input, &principal, None)
}

const PROJECT_AGENT_LIMIT_KEYS: [&str; 5] = [
    "maxConcurrentWorkers",
    "maxNewWorkersPerTurn",
    "maxWorkerCreationsPerGoal",
    "maxAutomaticContinuationsPerGoal",
    "maxRepairRoundsPerTask",
];

fn default_project_agent_limits() -> Value {
    json!({
        "maxConcurrentWorkers": 8,
        "maxNewWorkersPerTurn": 8,
        "maxWorkerCreationsPerGoal": 40,
        "maxAutomaticContinuationsPerGoal": 20,
        "maxRepairRoundsPerTask": 2,
    })
}

fn positive_limit_int(value: &Value) -> Option<i64> {
    let Value::Number(number) = value else {
        return None;
    };
    let parsed = number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|value| value.is_finite() && value.fract() == 0.0)
            .and_then(|value| {
                (value >= i64::MIN as f64 && value <= i64::MAX as f64).then_some(value as i64)
            })
    })?;
    (parsed >= 1).then_some(parsed)
}

fn parse_project_agent_limits(value: &Value) -> Option<Value> {
    let Value::Object(object) = value else {
        return None;
    };
    let mut limits = serde_json::Map::new();
    for key in PROJECT_AGENT_LIMIT_KEYS {
        let parsed = positive_limit_int(object.get(key)?)?;
        limits.insert(key.to_string(), Value::from(parsed));
    }
    Some(Value::Object(limits))
}

#[derive(Clone)]
struct StartGoalInput {
    request_id: String,
    project_id: String,
    objective: String,
    acceptance_criteria: Option<String>,
    limits: Option<Value>,
}

fn parse_start_goal_input(payload: &Value) -> Result<StartGoalInput, WsErr> {
    let request_id = create_task_required_string(payload, "requestId", Some(256))?;
    let project_id = create_task_required_string(payload, "projectId", None)?;
    let objective = create_task_required_string(payload, "objective", Some(16_000))?;
    let acceptance_criteria = match payload.get("acceptanceCriteria") {
        None => None,
        Some(Value::String(raw)) if raw.chars().count() <= 16_000 => Some(raw.clone()),
        Some(_) => return Err(err("Invalid tool input: acceptanceCriteria")),
    };
    let limits = match payload.get("limits") {
        None => None,
        Some(value) => Some(
            parse_project_agent_limits(value)
                .ok_or_else(|| err("Invalid tool input: limits"))?,
        ),
    };
    Ok(StartGoalInput {
        request_id,
        project_id,
        objective,
        acceptance_criteria,
        limits,
    })
}

fn load_required_config_limits(conn: &Connection, project_id: &str) -> Result<Value, WsErr> {
    let raw = conn
        .query_row(
            "SELECT limits_json FROM project_agent_configs WHERE project_id = ?1",
            [project_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|error| {
            mapped_service_error("Failed to load project coordinator.", err(error.to_string()))
        })?;
    let Some(limits_json) = raw else {
        return Err(WsErr(
            "Project Coordinator is not configured.".into(),
            Some("unconfigured"),
        ));
    };
    let Some(text) = limits_json else {
        return Ok(default_project_agent_limits());
    };
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| WsErr("Failed to load project coordinator.".into(), Some("invalid")))?;
    if parsed.is_null() {
        return Ok(default_project_agent_limits());
    }
    parse_project_agent_limits(&parsed)
        .ok_or_else(|| WsErr("Failed to load project coordinator.".into(), Some("invalid")))
}

fn start_goal_with_principal(
    conn: &Connection,
    input: &StartGoalInput,
    principal: &ProjectAgentThreadPrincipal,
) -> Result<Value, WsErr> {
    if principal.kind != "user" {
        return Err(WsErr(
            "Goal authorization can originate only from a user action.".into(),
            Some("forbidden"),
        ));
    }
    if let Some(existing) = replay_task_receipt(conn, &input.request_id, &input.project_id)? {
        return Ok(existing);
    }
    require_hub_project(conn, &input.project_id)?;
    let config_limits = load_required_config_limits(conn, &input.project_id)?;
    let open = get_active_goal(conn, &input.project_id)
        .map_err(|error| mapped_service_error("Failed to load project goal.", error))?;
    if open.is_some() {
        return Err(WsErr(
            "This project already has an active or paused goal.".into(),
            Some("conflict"),
        ));
    }
    let limits = input.limits.clone().unwrap_or(config_limits);
    let now = crate::todo::iso_now_ms();
    let goal = json!({
        "id": crate::orchestration_engine::uuid_v4(),
        "projectId": input.project_id,
        "objective": input.objective,
        "authorizationSource": "user",
        "scopeVersion": 1,
        "acceptanceCriteria": input
            .acceptance_criteria
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
        "limits": limits,
        "status": "active",
        "continuationCount": 0,
        "workerCreationCount": 0,
        "authorizedAt": now,
        "revision": 1,
        "createdAt": now,
        "updatedAt": now,
    });
    save_goal(conn, &goal, None)
        .map_err(|error| mapped_service_error("Failed to start project goal.", error))?;
    append_activity(
        conn,
        &input.project_id,
        "goal-started",
        "user",
        None,
        goal["id"].as_str(),
        None,
        &format!(
            "Started goal: {}",
            goal["objective"].as_str().unwrap_or_default()
        ),
        &now,
    )
    .map_err(|error| mapped_service_error("Failed to record project activity.", error))?;
    save_receipt_row(
        conn,
        &input.request_id,
        &input.project_id,
        "startGoal",
        &goal,
    )
    .map_err(|error| {
        mapped_service_error(
            "Failed to persist request receipt.",
            err(error.to_string()),
        )
    })?;
    Ok(goal)
}

fn start_goal(payload: &Value) -> Result<Value, WsErr> {
    let input = parse_start_goal_input(payload)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to start project goal."))?;
    let principal = ProjectAgentThreadPrincipal {
        kind: "user".to_string(),
        project_id: String::new(),
        task_id: None,
    };
    start_goal_with_principal(&conn, &input, &principal)
}

#[derive(Clone)]
struct UpdateGoalInput {
    request_id: String,
    project_id: String,
    goal_id: String,
    expected_revision: i64,
    objective: Option<String>,
    acceptance_criteria: Option<Option<String>>,
    scope_version: Option<i64>,
}

fn update_goal_required_int(payload: &Value, key: &str, min: i64) -> Result<i64, WsErr> {
    let Some(Value::Number(number)) = payload.get(key) else {
        return Err(err(format!("Invalid tool input: {key}")));
    };
    let value = number.as_i64().or_else(|| {
        number
            .as_f64()
            .filter(|value| value.is_finite() && value.fract() == 0.0)
            .and_then(|value| {
                (value >= i64::MIN as f64 && value <= i64::MAX as f64)
                    .then_some(value as i64)
            })
    });
    match value {
        Some(value) if value >= min => Ok(value),
        _ => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn parse_update_goal_input(payload: &Value) -> Result<UpdateGoalInput, WsErr> {
    let request_id = create_task_required_string(payload, "requestId", Some(256))?;
    let project_id = create_task_required_string(payload, "projectId", None)?;
    let goal_id = create_task_required_string(payload, "goalId", None)?;
    let expected_revision = update_goal_required_int(payload, "expectedRevision", 0)?;
    let objective = match payload.get("objective") {
        None => None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 16_000 {
                return Err(err("Invalid tool input: objective"));
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err(err("Invalid tool input: objective")),
    };
    let acceptance_criteria =
        update_task_optional_nullable_string(payload, "acceptanceCriteria", 16_000)?;
    let scope_version = match payload.get("scopeVersion") {
        None => None,
        Some(_) => Some(update_goal_required_int(payload, "scopeVersion", 1)?),
    };
    Ok(UpdateGoalInput {
        request_id,
        project_id,
        goal_id,
        expected_revision,
        objective,
        acceptance_criteria,
        scope_version,
    })
}

fn update_goal_with_principal(
    conn: &Connection,
    input: &UpdateGoalInput,
    principal: &ProjectAgentThreadPrincipal,
) -> Result<Value, WsErr> {
    if principal.kind != "user" {
        return Err(WsErr(
            "Changing authorized goal scope is a user action.".into(),
            Some("forbidden"),
        ));
    }
    if let Some(existing) = replay_task_receipt(conn, &input.request_id, &input.project_id)? {
        return Ok(existing);
    }
    require_hub_project(conn, &input.project_id)?;
    let current = get_goal(conn, &input.goal_id)
        .map_err(|_| WsErr("Failed to load project goal.".into(), Some("invalid")))?
        .ok_or_else(|| WsErr("Goal was not found.".into(), Some("not-found")))?;
    if current["projectId"].as_str() != Some(input.project_id.as_str()) {
        return Err(WsErr(
            "Goal does not belong to this project.".into(),
            Some("forbidden"),
        ));
    }
    let now = crate::todo::iso_now_ms();
    let mut updated = current.clone();
    {
        let object = updated.as_object_mut().unwrap();
        if let Some(objective) = &input.objective {
            object.insert("objective".into(), Value::String(objective.clone()));
        }
        match &input.acceptance_criteria {
            None => {}
            Some(None) => {
                object.insert("acceptanceCriteria".into(), Value::Null);
            }
            Some(Some(criteria)) => {
                object.insert(
                    "acceptanceCriteria".into(),
                    Value::String(criteria.clone()),
                );
            }
        }
        if let Some(scope_version) = input.scope_version {
            object.insert("scopeVersion".into(), json!(scope_version));
        }
        object.insert(
            "revision".into(),
            json!(current["revision"].as_i64().unwrap_or(0) + 1),
        );
        object.insert("updatedAt".into(), Value::String(now));
    }
    save_goal(conn, &updated, Some(input.expected_revision)).map_err(|error| {
        if is_revision_mismatch(&error) {
            revision_conflict_error()
        } else {
            WsErr("Failed to update project goal.".into(), Some("invalid"))
        }
    })?;
    append_activity(
        conn,
        &input.project_id,
        "goal-updated",
        "user",
        None,
        Some(&input.goal_id),
        None,
        "Updated authorized goal scope.",
        updated["updatedAt"].as_str().unwrap_or_default(),
    )
    .map_err(|_| WsErr("Failed to record project activity.".into(), Some("invalid")))?;
    save_receipt_row(
        conn,
        &input.request_id,
        &input.project_id,
        "updateGoal",
        &updated,
    )
    .map_err(|_| WsErr("Failed to persist request receipt.".into(), Some("invalid")))?;
    Ok(updated)
}

fn update_goal(payload: &Value) -> Result<Value, WsErr> {
    let input = parse_update_goal_input(payload)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to update project goal."))?;
    let principal = ProjectAgentThreadPrincipal {
        kind: "user".to_string(),
        project_id: String::new(),
        task_id: None,
    };
    update_goal_with_principal(&conn, &input, &principal)
}

struct GoalControlInput {
    project_id: String,
    goal_id: String,
    expected_revision: i64,
}

fn parse_goal_control_input(payload: &Value) -> Result<GoalControlInput, WsErr> {
    let _request_id = create_task_required_string(payload, "requestId", Some(256))?;
    let project_id = create_task_required_string(payload, "projectId", None)?;
    let goal_id = create_task_required_string(payload, "goalId", None)?;
    let expected_revision = update_goal_required_int(payload, "expectedRevision", 0)?;
    Ok(GoalControlInput {
        project_id,
        goal_id,
        expected_revision,
    })
}

fn mapped_service_error(message: &str, error: WsErr) -> WsErr {
    if is_revision_mismatch(&error) {
        revision_conflict_error()
    } else {
        WsErr(message.to_string(), Some("invalid"))
    }
}

fn dispatch_goal_interrupt(thread_id: &str) {
    let _ = crate::orchestration_engine::handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "thread.turn.interrupt",
            "commandId": crate::orchestration_engine::uuid_v4(),
            "threadId": thread_id,
            "createdAt": crate::todo::iso_now_ms(),
        }),
    );
}

fn update_goal_status_with_principal(
    conn: &Connection,
    input: &GoalControlInput,
    status: &str,
    kind: &str,
    summary: &str,
    principal: &ProjectAgentThreadPrincipal,
    principal_thread_id: Option<&str>,
) -> Result<Value, WsErr> {
    update_goal_status_with_interrupt(
        conn,
        input,
        status,
        kind,
        summary,
        principal,
        principal_thread_id,
        dispatch_goal_interrupt,
    )
}

fn update_goal_status_with_interrupt(
    conn: &Connection,
    input: &GoalControlInput,
    status: &str,
    kind: &str,
    summary: &str,
    principal: &ProjectAgentThreadPrincipal,
    principal_thread_id: Option<&str>,
    mut interrupt: impl FnMut(&str),
) -> Result<Value, WsErr> {
    if !(principal.kind == "user"
        || (principal.kind == "coordinator" && principal.project_id == input.project_id))
    {
        return Err(WsErr(
            "Goal controls require the user or coordinator.".into(),
            Some("forbidden"),
        ));
    }
    if status == "stopped" && principal.kind != "user" {
        return Err(WsErr(
            "Stopping a goal is a user action.".into(),
            Some("forbidden"),
        ));
    }
    require_hub_project(conn, &input.project_id)?;
    let current = get_goal(conn, &input.goal_id)
        .map_err(|error| mapped_service_error("Failed to load project goal.", error))?
        .ok_or_else(|| WsErr("Goal was not found.".into(), Some("not-found")))?;
    if current["projectId"].as_str() != Some(input.project_id.as_str()) {
        return Err(WsErr(
            "Goal does not belong to this project.".into(),
            Some("forbidden"),
        ));
    }
    if status == "active" && current["status"].as_str() == Some("stopped") {
        return Err(WsErr(
            "A stopped goal cannot be resumed.".into(),
            Some("invalid"),
        ));
    }
    let now = crate::todo::iso_now_ms();
    let mut updated = current.clone();
    {
        let object = updated.as_object_mut().unwrap();
        object.insert("status".into(), Value::String(status.to_string()));
        object.insert(
            "revision".into(),
            json!(current["revision"].as_i64().unwrap_or(0) + 1),
        );
        object.insert("updatedAt".into(), Value::String(now));
    }
    save_goal(conn, &updated, Some(input.expected_revision))
        .map_err(|error| mapped_service_error("Failed to update project goal.", error))?;
    let saved = updated;
    if status == "stopped" && current["status"].as_str() != Some("stopped") {
        let cfg = config_row(conn, &input.project_id)
            .map_err(|error| mapped_service_error("Failed to load project coordinator.", error))?
            .ok_or_else(|| {
                WsErr(
                    "Project Coordinator is not configured.".into(),
                    Some("unconfigured"),
                )
            })?;
        let coordinator_thread_id = cfg_get(&cfg, 0).ok_or_else(|| {
            WsErr(
                "Failed to load project coordinator.".into(),
                Some("invalid"),
            )
        })?;
        interrupt(&coordinator_thread_id);
        let tasks = query_tasks(
            conn,
            &input.project_id,
            saved["id"].as_str(),
            false,
            100,
            None,
        )
        .map_err(|error| mapped_service_error("Failed to list managed workers.", error))?;
        for task in &tasks {
            let Some(thread_id) = task["assignedThreadId"].as_str() else {
                continue;
            };
            let task_status = task["status"].as_str().unwrap_or_default();
            if task_status == "done" || task_status == "cancelled" {
                continue;
            }
            interrupt(thread_id);
        }
    }
    let actor_kind = if principal.kind == "user" {
        "user"
    } else {
        "coordinator"
    };
    let actor_thread_id = if principal.kind == "user" {
        None
    } else {
        principal_thread_id
    };
    append_activity(
        conn,
        &input.project_id,
        kind,
        actor_kind,
        actor_thread_id,
        Some(&input.goal_id),
        None,
        summary,
        saved["updatedAt"].as_str().unwrap_or_default(),
    )
    .map_err(|error| mapped_service_error("Failed to record project activity.", error))?;
    Ok(saved)
}

fn update_goal_status(
    payload: &Value,
    status: &str,
    kind: &str,
    summary: &str,
) -> Result<Value, WsErr> {
    let input = parse_goal_control_input(payload)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to update project goal."))?;
    let principal = ProjectAgentThreadPrincipal {
        kind: "user".to_string(),
        project_id: String::new(),
        task_id: None,
    };
    update_goal_status_with_principal(&conn, &input, status, kind, summary, &principal, None)
}

fn exclude_thread(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let thread_id = payload["threadId"].as_str().unwrap_or_default().to_string();
    let excluded = payload["excluded"].as_bool().unwrap_or(false);
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to update thread coverage."))?;
    require_hub_project(&conn, &project_id)?;
    require_config_exists(&conn, &project_id)?;
    let current = conn
        .query_row(
            "SELECT archived, summary_status, last_summarized_at FROM project_agent_thread_index \
             WHERE project_id = ?1 AND thread_id = ?2",
            rusqlite::params![&project_id, &thread_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let now = crate::todo::iso_now_ms();
    let entry = json!({
        "projectId": project_id,
        "threadId": thread_id,
        "excluded": excluded,
        "archived": current.as_ref().map(|(a,_,_)| *a == 1).unwrap_or(false),
        "summaryStatus": if excluded {
            "skipped"
        } else {
            current.as_ref().map(|(_,s,_)| s.as_str()).unwrap_or("pending")
        },
        "lastUpdatedAt": now,
        "lastSummarizedAt": current.as_ref().and_then(|(_,_,l)| l.clone()).map(Value::String).unwrap_or(Value::Null),
    });
    conn.execute(
        "INSERT OR REPLACE INTO project_agent_thread_index \
         (project_id, thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            project_id,
            thread_id,
            if excluded { 1 } else { 0 },
            if entry["archived"].as_bool() == Some(true) { 1 } else { 0 },
            entry["summaryStatus"].as_str(),
            entry["lastUpdatedAt"].as_str(),
            entry["lastSummarizedAt"].as_str(),
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    Ok(entry)
}

// ---- config row ----

fn config_row(conn: &Connection, project_id: &str) -> Result<Option<Vec<Option<String>>>, WsErr> {
    conn.query_row(
        "SELECT coordinator_thread_id, coordinator_name, coordinator_model_selection_json, \
         coordinator_provider_options_json, worker_routing_json, limits_json, capture_enabled, \
         enabled, automation_id, revision, created_at, updated_at, disabled_at, goal, icon, \
         coordinator_icon, coordinator_color, auto_memory_enabled, library_path, \
         library_remote_url, library_push_on_change, paused_at, archived_at, \
         paused_automation_ids \
         FROM project_agent_configs WHERE project_id = ?1",
        [project_id],
        |r| {
            let mut v = Vec::with_capacity(25);
            for i in 0..24 {
                let raw = r.get::<_, rusqlite::types::Value>(i)?;
                v.push(match raw {
                    rusqlite::types::Value::Null => None,
                    rusqlite::types::Value::Integer(n) => Some(n.to_string()),
                    rusqlite::types::Value::Real(f) => Some(f.to_string()),
                    rusqlite::types::Value::Text(s) => Some(s),
                    rusqlite::types::Value::Blob(_) => None,
                });
            }
            Ok(v)
        },
    )
    .optional()
    .map_err(|e| err(e.to_string()))
}

fn cfg_get(c: &[Option<String>], i: usize) -> Option<String> {
    c.get(i).cloned().flatten()
}

fn save_config(
    conn: &Connection,
    project_id: &str,
    c: &[Option<String>],
    expected_revision: Option<i64>,
) -> Result<(), WsErr> {
    if expected_revision.is_none() {
        conn.execute(
            "INSERT INTO project_agent_configs (project_id, coordinator_thread_id, \
             coordinator_name, coordinator_model_selection_json, \
             coordinator_provider_options_json, worker_routing_json, limits_json, \
             capture_enabled, enabled, automation_id, revision, created_at, updated_at, \
             disabled_at, goal, icon, coordinator_icon, coordinator_color, \
             auto_memory_enabled, library_path, library_remote_url, library_push_on_change, \
             paused_at, archived_at, paused_automation_ids) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25)",
            rusqlite::params![
                project_id,
                cfg_get(c, 0), cfg_get(c, 1), cfg_get(c, 2), cfg_get(c, 3), cfg_get(c, 4),
                cfg_get(c, 5), cfg_get(c, 6), cfg_get(c, 7), cfg_get(c, 8), cfg_get(c, 9),
                cfg_get(c, 10), cfg_get(c, 11), cfg_get(c, 12), cfg_get(c, 13), cfg_get(c, 14),
                cfg_get(c, 15), cfg_get(c, 16), cfg_get(c, 17), cfg_get(c, 18), cfg_get(c, 19),
                cfg_get(c, 20), cfg_get(c, 21), cfg_get(c, 22), cfg_get(c, 23),
            ],
        )
        .map_err(|error| err(error.to_string()))?;
        return Ok(());
    }
    let changed = conn
        .execute(
            "UPDATE project_agent_configs SET coordinator_thread_id=?2, coordinator_name=?3, \
             coordinator_model_selection_json=?4, coordinator_provider_options_json=?5, \
             worker_routing_json=?6, limits_json=?7, capture_enabled=?8, enabled=?9, \
             automation_id=?10, revision=?11, created_at=?12, updated_at=?13, disabled_at=?14, \
             goal=?15, icon=?16, coordinator_icon=?17, coordinator_color=?18, \
             auto_memory_enabled=?19, library_path=?20, library_remote_url=?21, \
             library_push_on_change=?22, paused_at=?23, archived_at=?24, \
             paused_automation_ids=?25 \
             WHERE project_id=?1 AND revision=?26",
            rusqlite::params![
                project_id,
                cfg_get(c, 0),
                cfg_get(c, 1),
                cfg_get(c, 2),
                cfg_get(c, 3),
                cfg_get(c, 4),
                cfg_get(c, 5),
                cfg_get(c, 6),
                cfg_get(c, 7),
                cfg_get(c, 8),
                cfg_get(c, 9),
                cfg_get(c, 10),
                cfg_get(c, 11),
                cfg_get(c, 12),
                cfg_get(c, 13),
                cfg_get(c, 14),
                cfg_get(c, 15),
                cfg_get(c, 16),
                cfg_get(c, 17),
                cfg_get(c, 18),
                cfg_get(c, 19),
                cfg_get(c, 20),
                cfg_get(c, 21),
                cfg_get(c, 22),
                cfg_get(c, 23),
                expected_revision.unwrap_or(0),
            ],
        )
        .map_err(|error| err(error.to_string()))?;
    if changed != 1 {
        return Err(err("revision mismatch"));
    }
    Ok(())
}

fn overview_for(conn: &Connection, project_id: &str) -> Result<Value, WsErr> {
    build_overview(conn, project_id, None)
}

fn list_enabled_automation_ids(conn: &Connection, project_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT automation_id FROM automation_definitions \
         WHERE project_id = ?1 AND enabled = 1 AND archived_at IS NULL",
    ) {
        if let Ok(rows) = stmt.query_map([project_id], |r| r.get::<_, String>(0)) {
            out = rows.flatten().collect();
        }
    }
    out
}

fn set_automations_enabled(conn: &Connection, ids: &[String], enabled: bool) {
    for id in ids {
        let _ = conn.execute(
            "UPDATE automation_definitions SET enabled = ?2, updated_at = ?3 WHERE automation_id = ?1",
            rusqlite::params![id, if enabled { 1 } else { 0 }, crate::todo::iso_now_ms()],
        );
    }
}

fn group_thread_ids(conn: &Connection, project_id: &str) -> Vec<(String, bool)> {
    // (thread_id, archived) for threads living in the project
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, archived_at FROM projection_threads WHERE project_id = ?1 AND deleted_at IS NULL",
    ) {
        if let Ok(rows) = stmt.query_map([project_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.is_some()))
        }) {
            out = rows.flatten().collect();
        }
    }
    out
}

fn dispatch_thread_result(cmd_type: &str, thread_id: &str) -> Result<(), WsErr> {
    crate::orchestration_engine::handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": cmd_type,
            "commandId": crate::orchestration_engine::uuid_v4(),
            "threadId": thread_id,
            "createdAt": crate::todo::iso_now_ms(),
        }),
    )
    .map(|_| ())
}

fn dispatch_thread(cmd_type: &str, thread_id: &str) {
    let _ = dispatch_thread_result(cmd_type, thread_id);
}

fn lifecycle_group(
    payload: &Value,
    action: &str,
    activity_summary: &'static str,
    fail_msg: &'static str,
) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let request_id = payload["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let conn = crate::orchestration_engine::open_state_rw().map_err(|_| err(fail_msg))?;
    if let Some(r) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(r);
    }
    require_hub_project(&conn, &project_id)?;
    let cfg = config_row(&conn, &project_id)?
        .ok_or_else(|| err("Project Coordinator is not configured."))?;
    let now = crate::todo::iso_now_ms();
    match action {
        "pause" | "archive" => {
            let flag_at = cfg_get(&cfg, if action == "pause" { 21 } else { 22 });
            if flag_at.is_none() {
                let ids = list_enabled_automation_ids(&conn, &project_id);
                set_automations_enabled(&conn, &ids, false);
                let mut c = cfg.clone();
                let mut paused: Vec<Value> = cfg_get(&cfg, 23)
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                for id in &ids {
                    if !paused.iter().any(|v| v.as_str() == Some(id)) {
                        paused.push(Value::String(id.clone()));
                    }
                }
                let idx = if action == "pause" { 21 } else { 22 };
                c[idx] = Some(now.clone());
                c[23] = Some(Value::Array(paused).to_string());
                c[9] = Some(
                    (cfg_get(&cfg, 9)
                        .and_then(|r| r.parse::<i64>().ok())
                        .unwrap_or(0)
                        + 1)
                    .to_string(),
                );
                c[11] = Some(now.clone());
                save_config(
                    &conn,
                    &project_id,
                    &c,
                    cfg_get(&cfg, 9).and_then(|r| r.parse().ok()),
                )
                .map_err(|error| mapped_service_error(fail_msg, error))?;
                let coord = cfg_get(&cfg, 0).unwrap_or_default();
                if action == "pause" {
                    // interrupt live turns on member threads
                    for (tid, _) in group_thread_ids(&conn, &project_id) {
                        if let Some(ts) = thread_state(&conn, &tid) {
                            if ts.working || ts.session_starting {
                                dispatch_thread("thread.turn.interrupt", &tid);
                            }
                        }
                    }
                    if !coord.is_empty() {
                        if let Some(ts) = thread_state(&conn, &coord) {
                            if ts.working {
                                dispatch_thread("thread.turn.interrupt", &coord);
                            }
                        }
                    }
                } else {
                    // archive: coordinator + group threads
                    if !coord.is_empty() {
                        dispatch_thread("thread.archive", &coord);
                    }
                    for (tid, arch) in group_thread_ids(&conn, &project_id) {
                        if !arch && tid != coord {
                            dispatch_thread("thread.archive", &tid);
                        }
                    }
                }
                append_activity(
                    &conn,
                    &project_id,
                    "config-updated",
                    "user",
                    None,
                    None,
                    None,
                    activity_summary,
                    &crate::todo::iso_now_ms(),
                )?;
            }
        }
        "resume" | "unarchive" => {
            let flag_idx = if action == "resume" { 21 } else { 22 };
            if cfg_get(&cfg, flag_idx).is_some() {
                let paused_at_set = cfg_get(&cfg, 21).is_some();
                let restore: Vec<String> = if action == "unarchive" && paused_at_set {
                    Vec::new()
                } else {
                    cfg_get(&cfg, 23)
                        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                        .unwrap_or_default()
                };
                set_automations_enabled(&conn, &restore, true);
                let mut c = cfg.clone();
                c[flag_idx] = None;
                if !(action == "unarchive" && paused_at_set) {
                    c[23] = Some("[]".to_string());
                }
                c[9] = Some(
                    (cfg_get(&cfg, 9)
                        .and_then(|r| r.parse::<i64>().ok())
                        .unwrap_or(0)
                        + 1)
                    .to_string(),
                );
                c[11] = Some(now.clone());
                save_config(
                    &conn,
                    &project_id,
                    &c,
                    cfg_get(&cfg, 9).and_then(|r| r.parse().ok()),
                )
                .map_err(|error| mapped_service_error(fail_msg, error))?;
                if action == "unarchive" {
                    let coord = cfg_get(&cfg, 0).unwrap_or_default();
                    if !coord.is_empty() {
                        dispatch_thread("thread.unarchive", &coord);
                    }
                    for (tid, arch) in group_thread_ids(&conn, &project_id) {
                        if arch && tid != coord {
                            dispatch_thread("thread.unarchive", &tid);
                        }
                    }
                }
                append_activity(
                    &conn,
                    &project_id,
                    "config-updated",
                    "user",
                    None,
                    None,
                    None,
                    activity_summary,
                    &crate::todo::iso_now_ms(),
                )?;
            }
        }
        _ => {}
    }
    let overview = overview_for(&conn, &project_id)?;
    store_receipt(&conn, &request_id, &project_id, action, &overview);
    Ok(overview)
}

fn link_project(payload: &Value, unlink: bool) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let linked_id = payload["linkedProjectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let request_id = payload["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let conn = crate::orchestration_engine::open_state_rw().map_err(|_| {
        err(if unlink {
            "Failed to unlink repository."
        } else {
            "Failed to link repository."
        })
    })?;
    if let Some(r) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(r);
    }
    require_hub_project(&conn, &project_id)?;
    if !unlink {
        if linked_id == project_id {
            return Err(err("A hub cannot link to itself."));
        }
        let shell = conn
            .query_row(
                "SELECT kind, title, workspace_root FROM projection_projects WHERE project_id = ?1",
                [&linked_id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let Some((kind, title, wroot)) = shell else {
            return Err(err(format!("Project \"{linked_id}\" was not found.")));
        };
        let home = home_dir();
        let chat_root = format!("{home}/Documents/Synara");
        let legacy_home = title == "Home"
            && (root_within(wroot.as_deref().unwrap_or(""), &chat_root)
                || root_within(wroot.as_deref().unwrap_or(""), &home));
        let _ = legacy_home; // equal-or-prefix: ordinary check is kind==project && !legacyHome(root==chatRoot||root==home)
        let normalized = normalize_root(wroot.as_deref().unwrap_or(""));
        let is_legacy = title == "Home"
            && (normalized == normalize_root(&chat_root) || normalized == normalize_root(&home));
        if kind.as_deref().unwrap_or("project") != "project" || is_legacy {
            return Err(err("Only ordinary repositories can be linked to a hub."));
        }
    }
    let ids = linked_ids(&conn, &project_id);
    let has = ids.iter().any(|v| v.as_str() == Some(linked_id.as_str()));
    if !unlink && !has {
        conn.execute(
            "INSERT INTO project_agent_linked_projects (project_id, linked_project_id, created_at) \
             VALUES (?1, ?2, ?3) ON CONFLICT (project_id, linked_project_id) DO NOTHING",
            rusqlite::params![&project_id, &linked_id, crate::todo::iso_now_ms()],
        )
        .map_err(|e| err(e.to_string()))?;
        let title: String = conn
            .query_row(
                "SELECT title FROM projection_projects WHERE project_id = ?1",
                [&linked_id],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| linked_id.clone());
        append_activity(
            &conn,
            &project_id,
            "config-updated",
            "user",
            None,
            None,
            None,
            &format!("Linked repository {title}"),
            &crate::todo::iso_now_ms(),
        )?;
    }
    if unlink && has {
        conn.execute(
            "DELETE FROM project_agent_linked_projects WHERE project_id = ?1 AND linked_project_id = ?2",
            rusqlite::params![&project_id, &linked_id],
        )
        .map_err(|e| err(e.to_string()))?;
        let title: String = conn
            .query_row(
                "SELECT title FROM projection_projects WHERE project_id = ?1",
                [&linked_id],
                |r| r.get(0),
            )
            .unwrap_or_else(|_| linked_id.clone());
        append_activity(
            &conn,
            &project_id,
            "config-updated",
            "user",
            None,
            None,
            None,
            &format!("Unlinked repository {title}"),
            &crate::todo::iso_now_ms(),
        )?;
    }
    if unlink && config_row(&conn, &project_id)?.is_none() {
        return Err(err("Project Coordinator is not configured."));
    }
    let overview = overview_for(&conn, &project_id)?;
    let op = if unlink {
        "unlinkProject"
    } else {
        "linkProject"
    };
    store_receipt(&conn, &request_id, &project_id, op, &overview);
    Ok(overview)
}

const MEMORY_AUTO_DOCUMENT_PATH: &str = "memory/MEMORY.md";
const MEMORY_THREAD_DOCUMENT_PREFIX: &str = "memory/threads/";
const MEMORY_NOTES_DOCUMENT_PREFIX: &str = "memory/notes/";
const MEMORY_INDEX_MAX_ENTRIES: usize = 256;

fn is_inbox_document_path(logical_path: &str) -> bool {
    logical_path.starts_with("inbox/")
}

fn is_user_owned_document_path(logical_path: &str) -> bool {
    logical_path == "instructions.md" || logical_path == "notes.md"
}

fn is_coordinator_curated_document_path(logical_path: &str) -> bool {
    logical_path == "decisions.md" || logical_path.starts_with("docs/")
}

fn is_generated_document_path(logical_path: &str) -> bool {
    logical_path == "overview.md" || logical_path == "archived.md"
}

fn is_memory_document_path(logical_path: &str) -> bool {
    logical_path.starts_with("memory/")
}

fn memory_thread_id_from_document_path(logical_path: &str) -> Option<&str> {
    if !logical_path.starts_with(MEMORY_THREAD_DOCUMENT_PREFIX) || !logical_path.ends_with(".md") {
        return None;
    }
    let end = logical_path.len().saturating_sub(3);
    if end < MEMORY_THREAD_DOCUMENT_PREFIX.len() {
        return None;
    }
    let thread_id = &logical_path[MEMORY_THREAD_DOCUMENT_PREFIX.len()..end];
    if thread_id.contains('/') {
        None
    } else {
        Some(thread_id)
    }
}

fn is_memory_note_document_path(logical_path: &str) -> bool {
    if !logical_path.starts_with(MEMORY_NOTES_DOCUMENT_PREFIX) || !logical_path.ends_with(".md") {
        return false;
    }
    let end = logical_path.len().saturating_sub(3);
    end >= MEMORY_NOTES_DOCUMENT_PREFIX.len()
        && !logical_path[MEMORY_NOTES_DOCUMENT_PREFIX.len()..end].contains('/')
}

fn can_write_memory_document(
    logical_path: &str,
    principal_kind: &str,
    principal_thread_id: Option<&str>,
) -> bool {
    if logical_path == MEMORY_AUTO_DOCUMENT_PATH {
        return principal_kind == "user" || principal_kind == "coordinator";
    }
    if is_memory_note_document_path(logical_path) {
        return principal_kind == "user";
    }
    let Some(thread_id) = memory_thread_id_from_document_path(logical_path) else {
        return false;
    };
    if !matches!(principal_kind, "worker" | "coordinator" | "group-member") {
        return false;
    }
    principal_thread_id == Some(thread_id)
}

fn enforce_write_document_acl(
    logical_path: &str,
    principal_kind: &str,
    principal_thread_id: Option<&str>,
    expected_revision_present: bool,
) -> Result<(), WsErr> {
    if is_memory_document_path(logical_path) {
        if !can_write_memory_document(logical_path, principal_kind, principal_thread_id) {
            return Err(err("This principal cannot write that memory document."));
        }
        if logical_path == MEMORY_AUTO_DOCUMENT_PATH
            && principal_kind != "user"
            && !expected_revision_present
        {
            return Err(err("Coordinator memory writes require the latest revision."));
        }
    } else if is_generated_document_path(logical_path) && principal_kind != "user" {
        return Err(err("Generated views cannot be overwritten directly."));
    }
    if is_user_owned_document_path(logical_path) && principal_kind != "user" {
        return Err(err("Only the user can edit project instructions and notes."));
    }
    if is_inbox_document_path(logical_path) {
        let own_inbox = principal_kind == "worker"
            && principal_thread_id.is_some_and(|thread_id| {
                logical_path.starts_with(&format!("inbox/{thread_id}/"))
            });
        if !(principal_kind == "user" || principal_kind == "coordinator" || own_inbox) {
            return Err(err("Workers can only write their own inbox entries."));
        }
    }
    if is_coordinator_curated_document_path(logical_path)
        && principal_kind != "user"
        && principal_kind != "coordinator"
    {
        return Err(err(
            "Only the user or the coordinator can rewrite curated project knowledge.",
        ));
    }
    if matches!(principal_kind, "group-member" | "unmanaged")
        && !is_memory_document_path(logical_path)
    {
        return Err(err("This thread has no write access to project documents."));
    }
    Ok(())
}

fn sanitize_memory_title(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn memory_note_summary(note: &str) -> String {
    if let Some(line) = note.lines().find(|line| !line.trim().is_empty()) {
        line.trim().chars().take(140).collect()
    } else {
        note.chars().take(140).collect()
    }
}

fn normalize_memory_note(value: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in value.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

fn memory_note_body(content: &str) -> String {
    normalize_memory_note(memory_note_content_without_heading(content))
}

fn slugify_memory_title(value: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in value.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug: String = slug
        .trim_matches('-')
        .chars()
        .take(48)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string();
    if slug.is_empty() { "note".into() } else { slug }
}

fn memory_note_content_without_heading(content: &str) -> &str {
    if !content.starts_with('#') {
        return content;
    }
    match content.find('\n') {
        Some(index) => &content[index + 1..],
        None => content,
    }
}

fn upsert_system_document(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
    content: &str,
) -> Result<(), WsErr> {
    upsert_system_document_with_author(conn, project_id, logical_path, content, None)
}

fn upsert_system_document_with_author(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
    content: &str,
    author_thread_id: Option<&str>,
) -> Result<(), WsErr> {
    let content_hash = format!("{:x}", Sha256::digest(content.as_bytes()));
    let head = conn
        .query_row(
            "SELECT revision, content_hash FROM project_agent_document_heads \
             WHERE project_id = ?1 AND logical_path = ?2",
            rusqlite::params![project_id, logical_path],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| err(error.to_string()))?;
    if head.as_ref().is_some_and(|(_, hash)| hash == &content_hash) {
        return Ok(());
    }
    let revision = head.map(|(revision, _)| revision + 1).unwrap_or(1);
    write_system_document_at_revision_with_author(
        conn,
        project_id,
        logical_path,
        revision,
        content,
        &crate::todo::iso_now_ms(),
        author_thread_id,
    )
}

fn memory_index_line_targets_path(line: &str, logical_path: &str) -> bool {
    if !line.starts_with("- [") {
        return false;
    }
    let link_segment = line.split(" \u{2014} ").next().unwrap_or(line);
    link_segment.ends_with(&format!("]({logical_path})"))
}

pub(crate) fn update_memory_index(
    conn: &Connection,
    project_id: &str,
    logical_path: &str,
    title: &str,
    summary: Option<&str>,
) -> Result<(), WsErr> {
    let current = conn
        .query_row(
            "SELECT content FROM project_agent_documents \
             WHERE project_id = ?1 AND logical_path = ?2 ORDER BY revision DESC LIMIT 1",
            rusqlite::params![project_id, MEMORY_AUTO_DOCUMENT_PATH],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| err("Failed to load the memory index."))?
        .unwrap_or_else(|| "# Memory\n".to_string());
    let mut lines: Vec<String> = current.split('\n').map(str::to_string).collect();
    let index = lines
        .iter()
        .position(|line| memory_index_line_targets_path(line, logical_path));
    match summary {
        None => {
            let Some(index) = index else {
                return Ok(());
            };
            lines.remove(index);
        }
        Some(summary) => {
            let entry = format!("- [{title}]({logical_path}) \u{2014} {summary}");
            if let Some(index) = index {
                lines[index] = entry;
            } else {
                lines.push(entry);
            }
            while lines.iter().filter(|line| line.starts_with("- [")).count()
                > MEMORY_INDEX_MAX_ENTRIES
            {
                let Some(oldest) = lines.iter().position(|line| {
                    line.starts_with("- [")
                        && !memory_index_line_targets_path(line, logical_path)
                }) else {
                    break;
                };
                lines.remove(oldest);
            }
        }
    }
    let mut next = lines.join("\n");
    while next.contains("\n\n\n") {
        next = next.replace("\n\n\n", "\n\n");
    }
    if !next.ends_with('\n') {
        next.push('\n');
    }
    upsert_system_document(conn, project_id, MEMORY_AUTO_DOCUMENT_PATH, &next)
}

fn write_document_with_principal(
    conn: &Connection,
    payload: &Value,
    principal_kind: &str,
    principal_thread_id: Option<&str>,
) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let request_id = payload["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    require_hub_project(conn, &project_id)?;
    if let Some(existing) = replay_receipt(conn, &request_id, &project_id) {
        return Ok(existing);
    }
    let logical_path = normalize_doc_path(payload["logicalPath"].as_str().unwrap_or(""))?;
    let expected_revision = payload["expectedRevision"].as_i64();
    enforce_write_document_acl(
        &logical_path,
        principal_kind,
        principal_thread_id,
        expected_revision.is_some(),
    )?;
    let head = conn
        .query_row(
            "SELECT revision, disk_hash, content_hash FROM project_agent_document_heads \
             WHERE project_id = ?1 AND logical_path = ?2",
            rusqlite::params![&project_id, &logical_path],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| err(e.to_string()))?;
    let has_head = head.is_some();
    let (current_revision, head_disk, head_content_hash) = head
        .map(|(revision, disk_hash, content_hash)| (revision, disk_hash, content_hash))
        .unwrap_or((0, None, String::new()));
    if let Some(expected) = expected_revision {
        if expected != current_revision {
            return Err(err(
                "Document changed. Reload and retry with the latest revision.",
            ));
        }
    }
    let disk = std::fs::read_to_string(doc_context_path(&project_id, &logical_path)).ok();
    let disk_hash = disk
        .as_deref()
        .map(|content| format!("{:x}", Sha256::digest(content.as_bytes())));
    let import_external = payload["importExternal"].as_bool() == Some(true);
    if has_head && !import_external && let Some(disk_hash) = disk_hash.as_deref() {
        let synced_marker = head_disk.as_deref().unwrap_or(head_content_hash.as_str());
        if disk_hash != synced_marker && disk_hash != head_content_hash {
            return Err(err(
                "The Markdown file changed outside Synara. Import the external copy explicitly instead of overwriting it.",
            ));
        }
    }
    let requested_content = payload["content"].as_str().unwrap_or_default().to_string();
    let content = if import_external {
        disk.clone().unwrap_or(requested_content)
    } else {
        requested_content
    };
    let now = crate::todo::iso_now_ms();
    let content_hash = format!("{:x}", Sha256::digest(content.as_bytes()));
    let revision_no = current_revision + 1;
    let author_kind = match principal_kind {
        "user" => "user",
        "coordinator" => "coordinator",
        _ => "worker",
    };
    let author_thread_id = if principal_kind == "user" {
        None
    } else {
        principal_thread_id
    };
    let rev = json!({
        "id": crate::orchestration_engine::uuid_v4(),
        "projectId": project_id,
        "logicalPath": logical_path,
        "revision": revision_no,
        "content": content,
        "contentHash": content_hash,
        "authorKind": author_kind,
        "authorThreadId": author_thread_id,
        "sources": payload["sources"].as_array().cloned().unwrap_or_default(),
        "createdAt": now,
    });
    conn.execute(
        "INSERT INTO project_agent_documents \
         (revision_id, project_id, logical_path, revision, content, content_hash, \
          author_kind, author_thread_id, sources_json, created_at) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        rusqlite::params![
            rev["id"].as_str(),
            project_id,
            logical_path,
            revision_no,
            content,
            content_hash,
            author_kind,
            author_thread_id,
            rev["sources"].to_string(),
            now,
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    // Keep the previous disk marker until the mirror write confirms; a failed
    // materialize then leaves head.diskHash equal to the real file state.
    conn.execute(
        "INSERT INTO project_agent_document_heads \
         (project_id, logical_path, revision, content_hash, disk_hash, conflict_pending, updated_at) \
         VALUES (?1,?2,?3,?4,?5,0,?6) \
         ON CONFLICT (project_id, logical_path) DO UPDATE SET \
           revision=?3, content_hash=?4, disk_hash=?5, conflict_pending=0, updated_at=?6",
        rusqlite::params![
            project_id, logical_path, revision_no, content_hash,
            head_disk.clone().unwrap_or_else(|| content_hash.clone()),
            now,
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    let mirror = doc_context_path(&project_id, &logical_path);
    if let Some(parent) = mirror.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|_| err("Failed to materialize project document."))?;
    }
    crate::projects_fileops::atomic_write(&mirror, content.as_bytes())
        .map_err(|_| err("Failed to materialize project document."))?;
    conn.execute(
        "UPDATE project_agent_document_heads SET disk_hash = ?3, conflict_pending = 0 \
         WHERE project_id = ?1 AND logical_path = ?2",
        rusqlite::params![project_id, logical_path, content_hash],
    )
    .map_err(|e| err(e.to_string()))?;
    append_activity_with_source(
        conn,
        &project_id,
        "document-written",
        author_kind,
        author_thread_id,
        None,
        None,
        Some(json!({"path": logical_path})),
        &format!("Wrote {logical_path}"),
        &now,
    )?;
    // User quick notes are user-owned writes, but group threads read them
    // through MEMORY.md, so keep that index in sync like remember-tool notes.
    if is_memory_note_document_path(&logical_path) {
        let first_line = content
            .split('\n')
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default();
        let headingless = if first_line.starts_with('#') {
            first_line.trim_start_matches('#').trim_start()
        } else {
            first_line
        };
        let title: String = sanitize_memory_title(headingless).chars().take(60).collect();
        let title = if title.is_empty() { "Note".to_string() } else { title };
        let summary = memory_note_summary(memory_note_content_without_heading(&content));
        update_memory_index(conn, &project_id, &logical_path, &title, Some(&summary))?;
    }
    store_receipt(conn, &request_id, &project_id, "writeDocument", &rev);
    Ok(rev)
}

fn write_document(payload: &Value) -> Result<Value, WsErr> {
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to write project document."))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|error| err(error.to_string()))?;
    write_document_with_principal(&conn, payload, "user", None)
}

pub(crate) fn write_document_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let request_id = trimmed_tool_input(args, "requestId", 256, false)?
        .unwrap_or_else(crate::orchestration_engine::uuid_v4);
    let project_id = trimmed_tool_input(args, "projectId", usize::MAX, true)?
        .unwrap_or_default();
    let logical_path = trimmed_tool_input(args, "logicalPath", 512, true)?
        .unwrap_or_default();
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return Err(err("Missing required argument: content"));
    };
    if content.chars().count() > 256 * 1024 {
        return Err(err("Invalid tool input: content"));
    }
    let expected_revision = match args.get("expectedRevision") {
        None => None,
        Some(value) => {
            let Some(number) = value.as_u64() else {
                return Err(err("Invalid tool input: expectedRevision"));
            };
            if number > i64::MAX as u64 {
                return Err(err("Invalid tool input: expectedRevision"));
            }
            Some(number as i64)
        }
    };
    if let Some(sources) = args.get("sources") {
        if !sources.is_array() {
            return Err(err("Invalid tool input: sources"));
        }
    }
    if let Some(import_external) = args.get("importExternal") {
        if !import_external.is_boolean() {
            return Err(err("Invalid tool input: importExternal"));
        }
    }
    let payload = json!({
        "requestId": request_id,
        "projectId": project_id,
        "logicalPath": logical_path,
        "content": content,
        "sources": args.get("sources").cloned().unwrap_or_else(|| json!([])),
        "importExternal": args.get("importExternal").and_then(Value::as_bool).unwrap_or(false),
        "expectedRevision": expected_revision,
    });
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to load project coordinator."))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|error| err(error.to_string()))?;
    let principal = resolve_project_agent_thread_principal(&conn, caller_thread)?;
    if principal.project_id != project_id {
        return Err(err(
            "This thread cannot access another project's coordinator.",
        ));
    }
    write_document_with_principal(
        &conn,
        &payload,
        &principal.kind,
        Some(caller_thread),
    )
}

fn group_memory_note_path(logical_path: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            Regex::new(r"^memory/[0-9]{4}-[0-9]{2}-[0-9]{2}-[a-z0-9][a-z0-9-]*\.md$").unwrap()
        })
        .is_match(logical_path)
}

fn read_group_memory_note_revisions(
    conn: &Connection,
    project_id: &str,
) -> Result<Vec<(String, String)>, WsErr> {
    let mut statement = conn
        .prepare(
            "SELECT logical_path FROM project_agent_document_heads \
             WHERE project_id = ?1 ORDER BY logical_path ASC",
        )
        .map_err(|_| err("Failed to list hub memory."))?;
    let rows = statement
        .query_map([project_id], |row| row.get::<_, String>(0))
        .map_err(|_| err("Failed to list hub memory."))?;
    let mut paths = Vec::new();
    for row in rows {
        let path = row.map_err(|_| err("Failed to list hub memory."))?;
        if group_memory_note_path(&path) {
            paths.push(path);
        }
    }
    let mut revisions = Vec::new();
    for path in paths {
        let content = conn
            .query_row(
                "SELECT content FROM project_agent_documents \
                 WHERE project_id = ?1 AND logical_path = ?2 ORDER BY revision DESC LIMIT 1",
                rusqlite::params![project_id, path],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| err("Failed to read hub memory."))?;
        if let Some(content) = content {
            revisions.push((path, content));
        }
    }
    Ok(revisions)
}

fn memory_request_id(args: &Value) -> Result<String, WsErr> {
    match args.get("requestId") {
        None | Some(Value::Null) => Ok(crate::orchestration_engine::uuid_v4()),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 256 {
                return Err(err("Invalid tool input: requestId"));
            }
            Ok(trimmed.to_string())
        }
        Some(_) => Err(err("Invalid tool input: requestId")),
    }
}

fn required_memory_tool_string(
    args: &Value,
    key: &str,
    max_chars: Option<usize>,
) -> Result<String, WsErr> {
    let Some(raw) = args.get(key).and_then(Value::as_str) else {
        return Err(err(format!("Invalid tool input: {key}")));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || max_chars.is_some_and(|max| trimmed.chars().count() > max) {
        return Err(err(format!("Invalid tool input: {key}")));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn remember_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let request_id = memory_request_id(args)?;
    let project_id = required_memory_tool_string(args, "projectId", None)?;
    let note = required_memory_tool_string(args, "note", Some(4_000))?;
    let title_input = match args.get("title") {
        None => None,
        Some(value) => {
            let Some(raw) = value.as_str() else {
                return Err(err("Invalid tool input: title"));
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 160 {
                return Err(err("Invalid tool input: title"));
            }
            Some(trimmed.to_string())
        }
    };

    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to load project coordinator."))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|error| err(error.to_string()))?;
    let principal = resolve_project_agent_thread_principal(&conn, caller_thread)?;
    if principal.project_id != project_id {
        return Err(err(
            "This thread cannot access another project's coordinator.",
        ));
    }
    require_hub_project(&conn, &project_id)?;
    if principal.kind == "user" || principal.kind == "unmanaged" {
        return Err(err("Only hub threads and the coordinator can save hub memory."));
    }
    if let Some(existing) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(existing);
    }

    let mut title = sanitize_memory_title(title_input.as_deref().unwrap_or_default());
    if title.is_empty() {
        title = memory_note_summary(&note).chars().take(60).collect();
    }
    if title.is_empty() {
        title = "Note".to_string();
    }
    let existing = read_group_memory_note_revisions(&conn, &project_id)?;
    let wanted = normalize_memory_note(&note);
    let duplicate = existing.iter().find(|(_, content)| {
        let have = memory_note_body(content);
        have == wanted
            || (have.len() >= 40
                && wanted.len() >= 40
                && (have.contains(&wanted) || wanted.contains(&have)))
    });
    if let Some((duplicate_path, duplicate_content)) = duplicate {
        let have = memory_note_body(duplicate_content);
        let extends_existing = wanted != have && wanted.contains(&have);
        if extends_existing {
            upsert_system_document_with_author(
                &conn,
                &project_id,
                duplicate_path,
                &format!("# {title}\n\n{note}\n"),
                Some(caller_thread),
            )?;
        }
        let summary = memory_note_summary(&note);
        update_memory_index(
            &conn,
            &project_id,
            duplicate_path,
            &title,
            Some(&summary),
        )?;
        let result = json!({
            "path": duplicate_path,
            "updated": extends_existing,
            "deduplicated": true,
        });
        store_receipt(&conn, &request_id, &project_id, "remember", &result);
        return Ok(result);
    }

    let existing_paths: std::collections::HashSet<&str> = existing
        .iter()
        .map(|(path, _)| path.as_str())
        .collect();
    let today = crate::todo::iso_now_ms()
        .get(..10)
        .unwrap_or("1970-01-01")
        .to_string();
    let slug = slugify_memory_title(&title);
    let mut logical_path = format!("memory/{today}-{slug}.md");
    let mut counter = 2;
    while existing_paths.contains(logical_path.as_str()) {
        logical_path = format!("memory/{today}-{slug}-{counter}.md");
        counter += 1;
    }
    upsert_system_document_with_author(
        &conn,
        &project_id,
        &logical_path,
        &format!("# {title}\n\n{note}\n"),
        Some(caller_thread),
    )?;
    let summary = memory_note_summary(&note);
    update_memory_index(&conn, &project_id, &logical_path, &title, Some(&summary))?;
    append_activity(
        &conn,
        &project_id,
        "document-written",
        if principal.kind == "coordinator" { "coordinator" } else { "worker" },
        Some(caller_thread),
        None,
        if principal.kind == "worker" {
            principal.task_id.as_deref()
        } else {
            None
        },
        &format!("Remembered: {title}"),
        &crate::todo::iso_now_ms(),
    )?;
    let result = json!({
        "path": logical_path,
        "updated": true,
        "deduplicated": false,
    });
    store_receipt(&conn, &request_id, &project_id, "remember", &result);
    Ok(result)
}

pub(crate) fn forget_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let request_id = memory_request_id(args)?;
    let project_id = required_memory_tool_string(args, "projectId", None)?;
    let raw_path = required_memory_tool_string(args, "path", None)?;

    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to load project coordinator."))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|error| err(error.to_string()))?;
    let principal = resolve_project_agent_thread_principal(&conn, caller_thread)?;
    if principal.project_id != project_id {
        return Err(err(
            "This thread cannot access another project's coordinator.",
        ));
    }
    require_hub_project(&conn, &project_id)?;
    if principal.kind == "user" || principal.kind == "unmanaged" {
        return Err(err("Only hub threads and the coordinator can remove hub memory."));
    }
    if let Some(existing) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(existing);
    }
    let logical_path = normalize_doc_path(&raw_path).map_err(|_| {
        err(format!(
            "Memory path \"{raw_path}\" is not a valid document path."
        ))
    })?;
    if !group_memory_note_path(&logical_path) {
        return Err(err(
            "Only hub memory notes (memory/<date>-<slug>.md) can be forgotten.",
        ));
    }
    let head_exists = conn
        .query_row(
            "SELECT 1 FROM project_agent_document_heads WHERE project_id = ?1 AND logical_path = ?2",
            rusqlite::params![project_id, logical_path],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| err("Failed to load hub memory."))?
        .is_some();
    if !head_exists {
        let result = json!({"deleted": false});
        store_receipt(&conn, &request_id, &project_id, "forget", &result);
        return Ok(result);
    }
    let delete_tx = conn
        .unchecked_transaction()
        .map_err(|_| err("Failed to remove hub memory."))?;
    delete_tx
        .execute(
            "DELETE FROM project_agent_documents WHERE project_id = ?1 AND logical_path = ?2",
            rusqlite::params![project_id, logical_path],
        )
        .map_err(|_| err("Failed to remove hub memory."))?;
    delete_tx
        .execute(
            "DELETE FROM project_agent_document_heads WHERE project_id = ?1 AND logical_path = ?2",
            rusqlite::params![project_id, logical_path],
        )
        .map_err(|_| err("Failed to remove hub memory."))?;
    delete_tx
        .commit()
        .map_err(|_| err("Failed to remove hub memory."))?;
    let mirror = doc_context_path(&project_id, &logical_path);
    match std::fs::remove_file(&mirror) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(err("Failed to remove the memory mirror file.")),
    }
    update_memory_index(&conn, &project_id, &logical_path, "", None)?;
    append_activity(
        &conn,
        &project_id,
        "document-written",
        if principal.kind == "coordinator" { "coordinator" } else { "worker" },
        Some(caller_thread),
        None,
        if principal.kind == "worker" {
            principal.task_id.as_deref()
        } else {
            None
        },
        &format!("Forgot memory {logical_path}"),
        &crate::todo::iso_now_ms(),
    )?;
    let result = json!({"deleted": true});
    store_receipt(&conn, &request_id, &project_id, "forget", &result);
    Ok(result)
}

const CONFIGURE_COORDINATOR_NAME_MAX: usize = 160;
const CONFIGURE_GOAL_MAX: usize = 8_000;
const CONFIGURE_ICON_MAX: usize = 64;
const CONFIGURE_ICON_COLOR_MAX: usize = 64;
const CONFIGURE_COLOR_MAX: usize = 32;
const CONFIGURE_USER_DISPLAY_NAME_MAX: usize = 120;
const CONFIGURE_GREETING_MAX: usize = 2_000;
const CONFIGURE_LIBRARY_REMOTE_URL_MAX: usize = 2_048;
const CONFIGURE_IMPORTED_INSTRUCTIONS_MAX: usize = 256 * 1024;
const NEW_HUB_MAX_CONCURRENT_WORKERS: i64 = 3;
const PROVIDER_START_OPTION_KEYS: [&str; 10] = [
    "codex",
    "claudeAgent",
    "cursor",
    "devin",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "omp",
];

#[derive(Clone)]
struct ConfigureInput {
    request_id: String,
    project_id: String,
    coordinator_name: Option<String>,
    coordinator_model_selection: Value,
    coordinator_provider_options: Option<Value>,
    worker_routing: Option<Value>,
    limits: Option<Value>,
    capture_enabled: Option<bool>,
    expected_revision: Option<i64>,
    imported_instructions: Option<String>,
    goal: Option<String>,
    icon: Option<Option<String>>,
    coordinator_icon: Option<Option<String>>,
    coordinator_color: Option<Option<String>>,
    auto_memory_enabled: Option<bool>,
    user_display_name: Option<String>,
    greeting: Option<String>,
    library_path: Option<Option<String>>,
    library_remote_url: Option<Option<String>>,
    library_push_on_change: Option<bool>,
}

fn configure_optional_trimmed_string(
    payload: &Value,
    key: &str,
    max_chars: usize,
) -> Result<Option<String>, WsErr> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > max_chars {
                return Err(err(format!("Invalid tool input: {key}")));
            }
            Ok(Some(trimmed.to_string()))
        }
        Some(_) => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn configure_optional_nullable_trimmed_string(
    payload: &Value,
    key: &str,
    max_chars: usize,
) -> Result<Option<Option<String>>, WsErr> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > max_chars {
                return Err(err(format!("Invalid tool input: {key}")));
            }
            Ok(Some(Some(trimmed.to_string())))
        }
        Some(_) => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn configure_optional_raw_string(
    payload: &Value,
    key: &str,
    max_chars: usize,
) -> Result<Option<String>, WsErr> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::String(raw)) if raw.chars().count() <= max_chars => Ok(Some(raw.clone())),
        Some(_) => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn configure_optional_bool(payload: &Value, key: &str) -> Result<Option<bool>, WsErr> {
    match payload.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(err(format!("Invalid tool input: {key}"))),
    }
}

fn normalize_configure_provider_options(raw: &Value, key: &str) -> Result<Value, WsErr> {
    let Some(source) = raw.as_object() else {
        return Err(err(format!("Invalid tool input: {key}")));
    };
    let mut out = serde_json::Map::new();
    for provider in PROVIDER_START_OPTION_KEYS {
        if let Some(value) = source.get(provider) {
            if !value.is_object() {
                return Err(err(format!("Invalid tool input: {key}")));
            }
            out.insert(provider.to_string(), value.clone());
        }
    }
    Ok(Value::Object(out))
}

fn normalize_configure_worker_routing(raw: &Value) -> Result<Value, WsErr> {
    let Some(source) = raw.as_object() else {
        return Err(err("Invalid tool input: workerRouting"));
    };
    let mut out = serde_json::Map::new();
    if let Some(value) = source.get("modelSelection") {
        let normalized = crate::projects_provision::normalize_model_selection(value)
            .map_err(|_| err("Invalid tool input: workerRouting"))?;
        out.insert("modelSelection".to_string(), normalized);
    }
    if let Some(value) = source.get("providerOptions") {
        let normalized = normalize_configure_provider_options(value, "workerRouting")?;
        out.insert("providerOptions".to_string(), normalized);
    }
    if let Some(value) = source.get("environment") {
        match value.as_str() {
            Some(mode) if matches!(mode, "local" | "worktree") => {
                out.insert("environment".to_string(), json!(mode));
            }
            _ => return Err(err("Invalid tool input: workerRouting")),
        }
    }
    if let Some(value) = source.get("runtimeMode") {
        match value.as_str() {
            Some(mode) if matches!(mode, "approval-required" | "full-access") => {
                out.insert("runtimeMode".to_string(), json!(mode));
            }
            _ => return Err(err("Invalid tool input: workerRouting")),
        }
    }
    Ok(Value::Object(out))
}

fn parse_configure_input_inner(
    payload: &Value,
    apply_contract_defaults: bool,
) -> Result<ConfigureInput, WsErr> {
    let request_id = create_task_required_string(payload, "requestId", Some(256))?;
    let project_id = create_task_required_string(payload, "projectId", None)?;
    let coordinator_name = configure_optional_trimmed_string(
        payload,
        "coordinatorName",
        CONFIGURE_COORDINATOR_NAME_MAX,
    )?;
    let model_selection_raw = payload
        .get("coordinatorModelSelection")
        .ok_or_else(|| err("Invalid tool input: coordinatorModelSelection"))?;
    let coordinator_model_selection =
        crate::projects_provision::normalize_model_selection(model_selection_raw)
            .map_err(|_| err("Invalid tool input: coordinatorModelSelection"))?;
    let coordinator_provider_options = match payload.get("coordinatorProviderOptions") {
        None => None,
        Some(value) => Some(normalize_configure_provider_options(
            value,
            "coordinatorProviderOptions",
        )?),
    };
    let worker_routing = match payload.get("workerRouting") {
        None => None,
        Some(value) => Some(normalize_configure_worker_routing(value)?),
    };
    let mut limits = match payload.get("limits") {
        None => None,
        Some(value) => Some(
            parse_project_agent_limits(value)
                .ok_or_else(|| err("Invalid tool input: limits"))?,
        ),
    };
    if apply_contract_defaults && limits.is_none() {
        limits = Some(default_project_agent_limits());
    }
    let mut capture_enabled = configure_optional_bool(payload, "captureEnabled")?;
    if apply_contract_defaults && capture_enabled.is_none() {
        capture_enabled = Some(true);
    }
    let expected_revision = match payload.get("expectedRevision") {
        None => None,
        Some(_) => Some(update_goal_required_int(payload, "expectedRevision", 0)?),
    };
    let imported_instructions = configure_optional_raw_string(
        payload,
        "importedInstructions",
        CONFIGURE_IMPORTED_INSTRUCTIONS_MAX,
    )?;
    let goal = configure_optional_raw_string(payload, "goal", CONFIGURE_GOAL_MAX)?;
    let icon = configure_optional_nullable_trimmed_string(payload, "icon", CONFIGURE_ICON_MAX)?;
    let coordinator_icon = configure_optional_nullable_trimmed_string(
        payload,
        "coordinatorIcon",
        CONFIGURE_ICON_COLOR_MAX,
    )?;
    let coordinator_color = configure_optional_nullable_trimmed_string(
        payload,
        "coordinatorColor",
        CONFIGURE_COLOR_MAX,
    )?;
    let auto_memory_enabled = configure_optional_bool(payload, "autoMemoryEnabled")?;
    let user_display_name = configure_optional_trimmed_string(
        payload,
        "userDisplayName",
        CONFIGURE_USER_DISPLAY_NAME_MAX,
    )?;
    let greeting =
        configure_optional_trimmed_string(payload, "greeting", CONFIGURE_GREETING_MAX)?;
    let library_path = configure_optional_nullable_trimmed_string(
        payload,
        "libraryPath",
        usize::MAX,
    )?;
    let library_remote_url = match payload.get("libraryRemoteUrl") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > CONFIGURE_LIBRARY_REMOTE_URL_MAX
                || !valid_library_remote_url(trimmed)
            {
                return Err(err(
                    "The library remote URL must start with https:// or ssh:// or use git@host:path form.",
                ));
            }
            Some(Some(trimmed.to_string()))
        }
        Some(_) => return Err(err("Invalid tool input: libraryRemoteUrl")),
    };
    let library_push_on_change = configure_optional_bool(payload, "libraryPushOnChange")?;
    Ok(ConfigureInput {
        request_id,
        project_id,
        coordinator_name,
        coordinator_model_selection,
        coordinator_provider_options,
        worker_routing,
        limits,
        capture_enabled,
        expected_revision,
        imported_instructions,
        goal,
        icon,
        coordinator_icon,
        coordinator_color,
        auto_memory_enabled,
        user_display_name,
        greeting,
        library_path,
        library_remote_url,
        library_push_on_change,
    })
}

fn parse_configure_input(payload: &Value) -> Result<ConfigureInput, WsErr> {
    parse_configure_input_inner(payload, true)
}

#[cfg(test)]
fn parse_configure_service_input(payload: &Value) -> Result<ConfigureInput, WsErr> {
    parse_configure_input_inner(payload, false)
}

fn new_hub_default_limits() -> Value {
    let mut limits = default_project_agent_limits();
    limits["maxConcurrentWorkers"] = json!(NEW_HUB_MAX_CONCURRENT_WORKERS);
    limits
}

fn dispatch_orchestration_command(command: &Value) -> Result<Value, WsErr> {
    crate::orchestration_engine::handle("orchestration.dispatchCommand", command)
}

struct AutomationDefinitionState {
    id: String,
    project_id: String,
    prompt: String,
    schedule_json: String,
    next_run_at: Option<String>,
    model_selection_json: Option<String>,
    runtime_mode: String,
    interaction_mode: String,
    worktree_mode: String,
    mode: String,
    target_thread_id: Option<String>,
    enabled: bool,
    disabled_reason: Option<String>,
    proposal_state: Option<String>,
    archived_at: Option<String>,
    max_iterations: Option<i64>,
    iteration_count: i64,
    updated_at: String,
}

fn load_automation_definition_state(
    conn: &Connection,
    automation_id: &str,
) -> Result<Option<AutomationDefinitionState>, WsErr> {
    conn.query_row(
        "SELECT automation_id, project_id, prompt, schedule_json, next_run_at, \
         model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
         target_thread_id, enabled, disabled_reason, proposal_state, archived_at, \
         max_iterations, COALESCE(iteration_count, 0), \
         COALESCE(updated_at, created_at, '') \
         FROM automation_definitions WHERE automation_id = ?1",
        [automation_id],
        |row| {
            Ok(AutomationDefinitionState {
                id: row.get(0)?,
                project_id: row.get(1)?,
                prompt: row.get(2)?,
                schedule_json: row.get(3)?,
                next_run_at: row.get(4)?,
                model_selection_json: row.get(5)?,
                runtime_mode: row.get(6)?,
                interaction_mode: row.get(7)?,
                worktree_mode: row.get(8)?,
                mode: row.get(9)?,
                target_thread_id: row.get(10)?,
                enabled: row.get::<_, i64>(11)? != 0,
                disabled_reason: row.get(12)?,
                proposal_state: row.get(13)?,
                archived_at: row.get(14)?,
                max_iterations: row.get(15)?,
                iteration_count: row.get(16)?,
                updated_at: row.get(17)?,
            })
        },
    )
    .optional()
    .map_err(|error| err(error.to_string()))
}

fn next_automation_updated_at(previous: &str, now: &str) -> String {
    let parse_ms = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .map(|date| date.timestamp_millis())
            .ok()
    };
    let previous_ms = parse_ms(previous);
    let candidate_ms = parse_ms(now);
    match (previous_ms, candidate_ms) {
        (Some(previous_ms), Some(candidate_ms)) if candidate_ms <= previous_ms => {
            crate::claude_monitor::iso_from_ms(previous_ms + 1)
        }
        _ => now.to_string(),
    }
}

fn merged_automation_next_run_at(
    definition: &AutomationDefinitionState,
    now: &str,
) -> Option<String> {
    let schedule: Value = serde_json::from_str(&definition.schedule_json).unwrap_or(Value::Null);
    match schedule.get("type").and_then(Value::as_str).unwrap_or("") {
        "manual" | "project-event" => None,
        _ => {
            if let Some(current) = definition
                .next_run_at
                .as_deref()
                .filter(|value| !value.is_empty())
            {
                Some(current.to_string())
            } else {
                crate::automation_schedule::compute_next_run_at(&schedule, now, None)
                    .ok()
                    .flatten()
            }
        }
    }
}

fn unresolved_automation_model_selection(definition: &AutomationDefinitionState) -> bool {
    definition
        .model_selection_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|model| model.get("instanceId").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|instance_id| instance_id.starts_with("synara_unresolved_automation_"))
}

fn require_mutable_automation(definition: &AutomationDefinitionState) -> Result<(), WsErr> {
    if definition.archived_at.is_some() {
        return Err(err("Automation has been deleted."));
    }
    if definition.proposal_state.as_deref() == Some("pending") {
        return Err(err(
            "Pending automation proposals must be accepted or dismissed first.",
        ));
    }
    Ok(())
}

fn update_automation_model_selection(
    conn: &Connection,
    automation_id: &str,
    model_selection: &Value,
    now: &str,
) -> Result<(), WsErr> {
    let definition = load_automation_definition_state(conn, automation_id)?
        .ok_or_else(|| err("Automation was not found."))?;
    require_mutable_automation(&definition)?;
    if definition.enabled && unresolved_automation_model_selection(&definition) {
        return Err(err(
            "Automation uses an unresolved legacy provider account. Select a configured provider account before enabling or running it.",
        ));
    }
    let next_run_at = merged_automation_next_run_at(&definition, now);
    let updated_at = next_automation_updated_at(&definition.updated_at, now);
    let changed = conn
        .execute(
            "UPDATE automation_definitions SET model_selection_json = ?2, next_run_at = ?3, \
             updated_at = ?4 WHERE automation_id = ?1 AND updated_at = ?5",
            rusqlite::params![
                automation_id,
                model_selection.to_string(),
                next_run_at,
                updated_at,
                definition.updated_at,
            ],
        )
        .map_err(|error| err(error.to_string()))?;
    if changed != 1 {
        return Err(err("The automation changed while saving. Try again."));
    }
    Ok(())
}

fn ensure_project_bot_heartbeat(
    conn: &Connection,
    project_id: &str,
    automation_id: &str,
    now: &str,
) -> Result<(), WsErr> {
    let Some(definition) = load_automation_definition_state(conn, automation_id)? else {
        return Ok(());
    };
    if definition.project_id != project_id || definition.archived_at.is_some() {
        return Ok(());
    }
    if definition.prompt == PROJECT_BOT_HEARTBEAT_PROMPT {
        return Ok(());
    }
    require_mutable_automation(&definition)?;
    if definition.enabled && unresolved_automation_model_selection(&definition) {
        return Err(err(
            "Automation uses an unresolved legacy provider account. Select a configured provider account before enabling or running it.",
        ));
    }
    let next_run_at = merged_automation_next_run_at(&definition, now);
    let updated_at = next_automation_updated_at(&definition.updated_at, now);
    let changed = conn
        .execute(
            "UPDATE automation_definitions SET prompt = ?2, next_run_at = ?3, updated_at = ?4 \
             WHERE automation_id = ?1 AND archived_at IS NULL AND updated_at = ?5",
            rusqlite::params![
                automation_id,
                PROJECT_BOT_HEARTBEAT_PROMPT,
                next_run_at,
                updated_at,
                definition.updated_at,
            ],
        )
        .map_err(|error| err(error.to_string()))?;
    if changed != 1 {
        return Err(err("The automation changed while saving. Try again."));
    }
    Ok(())
}

fn assigned_worker_thread_ids(
    conn: &Connection,
    project_id: &str,
) -> Result<HashSet<String>, WsErr> {
    let mut ids = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT thread_id FROM project_agent_managed_workers WHERE project_id = ?1")
            .map_err(|error| err(error.to_string()))?;
        let rows = stmt
            .query_map([project_id], |row| row.get::<_, String>(0))
            .map_err(|error| err(error.to_string()))?;
        for row in rows {
            ids.insert(row.map_err(|error| err(error.to_string()))?);
        }
    }
    {
        let mut stmt = conn
            .prepare(
                "SELECT assigned_thread_id FROM project_agent_tasks \
                 WHERE project_id = ?1 AND archived_at IS NULL \
                   AND assigned_thread_id IS NOT NULL \
                 ORDER BY created_at DESC, task_id DESC LIMIT 500",
            )
            .map_err(|error| err(error.to_string()))?;
        let rows = stmt
            .query_map([project_id], |row| row.get::<_, String>(0))
            .map_err(|error| err(error.to_string()))?;
        for row in rows {
            ids.insert(row.map_err(|error| err(error.to_string()))?);
        }
    }
    Ok(ids)
}

fn automation_permission_snapshot(definition: &AutomationDefinitionState, now: &str) -> Value {
    let model_selection = definition
        .model_selection_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(|value| !value.is_null())
        .unwrap_or_else(crate::orchestration_engine::default_model_selection);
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
    json!({
        "provider": provider,
        "modelSelection": model_selection,
        "runtimeMode": definition.runtime_mode,
        "interactionMode": definition.interaction_mode,
        "worktreeMode": if definition.worktree_mode.is_empty() { "auto" } else { definition.worktree_mode.as_str() },
        "allowedCapabilities": capabilities,
        "createdAt": now,
    })
}

fn restart_exhausted_automation_loop(
    conn: &Connection,
    definition: &mut AutomationDefinitionState,
    now: &str,
) -> Result<(), WsErr> {
    let Some(max_iterations) = definition.max_iterations else {
        return Ok(());
    };
    if definition.iteration_count < max_iterations
        || definition.disabled_reason.as_deref() == Some("failures")
    {
        return Ok(());
    }
    let schedule: Value = serde_json::from_str(&definition.schedule_json).unwrap_or(Value::Null);
    let schedule_type = schedule.get("type").and_then(Value::as_str).unwrap_or("");
    let (enabled, next_run_at) = if matches!(schedule_type, "manual" | "project-event") {
        (true, None)
    } else {
        let computed =
            crate::automation_schedule::compute_next_run_at_after(&schedule, now, now, None)
                .ok()
                .flatten();
        let spacing_ok = crate::automation_schedule::compute_schedule_spacing_seconds(&schedule, now)
            .ok()
            .flatten()
            .map(|spacing| spacing >= 60)
            .unwrap_or(true);
        let enabled = computed.is_some() && spacing_ok;
        (enabled, computed.filter(|_| enabled))
    };
    conn.execute(
        "UPDATE automation_definitions SET enabled = ?2, iteration_count = 0, \
         consecutive_failure_count = CASE WHEN ?2 = 1 THEN 0 ELSE consecutive_failure_count END, \
         disabled_reason = CASE WHEN ?2 = 1 THEN NULL ELSE disabled_reason END, \
         disabled_at = CASE WHEN ?2 = 1 THEN NULL ELSE disabled_at END, \
         next_run_at = ?3, updated_at = ?4 WHERE automation_id = ?1",
        rusqlite::params![
            definition.id,
            if enabled { 1 } else { 0 },
            next_run_at,
            now,
        ],
    )
    .map_err(|error| err(error.to_string()))?;
    definition.enabled = enabled;
    definition.iteration_count = 0;
    definition.next_run_at = next_run_at;
    if enabled {
        definition.disabled_reason = None;
    }
    Ok(())
}

fn run_automation_now_internal(
    conn: &Connection,
    automation_id: &str,
    now: &str,
) -> Result<(), WsErr> {
    let mut definition = load_automation_definition_state(conn, automation_id)?
        .ok_or_else(|| err("Automation was not found."))?;
    require_mutable_automation(&definition)?;
    if unresolved_automation_model_selection(&definition) {
        return Err(err(
            "Automation uses an unresolved legacy provider account. Select a configured provider account before enabling or running it.",
        ));
    }
    if !definition.enabled && definition.disabled_reason.as_deref() == Some("failures") {
        return Err(err("Re-enable the automation before running it again."));
    }
    if definition.mode == "heartbeat" && definition.target_thread_id.is_none() {
        return Err(err(
            "Heartbeat automation has no target thread to continue.",
        ));
    }
    restart_exhausted_automation_loop(conn, &mut definition, now)?;
    let continuation_thread_id = if definition.mode == "heartbeat" || definition.mode == "dedicated" {
        definition.target_thread_id.clone()
    } else {
        None
    };
    let run_id = crate::orchestration_engine::uuid_v4();
    let snapshot = automation_permission_snapshot(&definition, now).to_string();
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| err(error.to_string()))?;
    let changed = tx
        .execute(
            "UPDATE automation_definitions SET iteration_count = iteration_count + 1, \
             updated_at = ?2 WHERE automation_id = ?1 AND archived_at IS NULL \
               AND (max_iterations IS NULL OR iteration_count < max_iterations)",
            rusqlite::params![automation_id, now],
        )
        .map_err(|error| err(error.to_string()))?;
    if changed != 1 {
        return Err(err(
            "Automation run capacity or iteration limit was reached.",
        ));
    }
    tx.execute(
        "INSERT INTO automation_runs \
         (run_id, automation_id, project_id, thread_id, turn_id, trigger_type, status, \
          scheduled_for, deferred_until, claimed_by, claimed_at, lease_expires_at, \
          started_at, finished_at, thread_create_command_id, turn_start_command_id, \
          message_id, error, result_json, permission_snapshot_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, NULL, 'manual', 'pending', ?5, NULL, NULL, NULL, NULL, \
                 NULL, NULL, ?6, ?7, ?8, NULL, NULL, ?9, ?5, ?5)",
        rusqlite::params![
            run_id,
            automation_id,
            definition.project_id,
            continuation_thread_id,
            now,
            if continuation_thread_id.is_some() {
                None::<String>
            } else {
                Some(format!("{run_id}-thread-create"))
            },
            format!("{run_id}-turn-start"),
            format!("{run_id}-message"),
            snapshot,
        ],
    )
    .map_err(|error| err(error.to_string()))?;
    tx.commit().map_err(|error| err(error.to_string()))?;
    Ok(())
}

fn configure_with_principal(
    conn: &Connection,
    input: &ConfigureInput,
    principal: &ProjectAgentThreadPrincipal,
) -> Result<Value, WsErr> {
    let provider_settings = crate::server_settings::current();
    let provider_statuses = crate::provider_cache::provider_statuses();
    configure_with_principal_and_effects(
        conn,
        input,
        principal,
        &provider_settings,
        &provider_statuses,
        &dispatch_orchestration_command,
    )
}

fn configure_with_principal_and_effects(
    conn: &Connection,
    input: &ConfigureInput,
    principal: &ProjectAgentThreadPrincipal,
    provider_settings: &Value,
    provider_statuses: &[Value],
    dispatch: &dyn Fn(&Value) -> Result<Value, WsErr>,
) -> Result<Value, WsErr> {
    let _project_permit = acquire_project_lock(&input.project_id);
    if principal.kind != "user" {
        return Err(WsErr(
            "Only the user can configure Project Coordinator.".into(),
            Some("forbidden"),
        ));
    }
    if let Some(existing_receipt) =
        replay_task_receipt(conn, &input.request_id, &input.project_id)?
    {
        return Ok(existing_receipt);
    }
    let project_title = resolve_group_coordinator_project(conn, &input.project_id)?;
    let existing = config_row(conn, &input.project_id)
        .map_err(|error| mapped_service_error("Failed to load project coordinator.", error))?;
    let provider = input
        .coordinator_model_selection
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let display = provider_display_name(&provider);
    let provider_config = &provider_settings["providers"][provider.as_str()];
    if provider_config.is_object()
        && provider_config.get("enabled").and_then(Value::as_bool) == Some(false)
    {
        return Err(WsErr(
            format!("{display} is disabled in Settings > Providers."),
            Some("invalid"),
        ));
    }
    let provider_status = provider_statuses.iter().find(|status| {
        status.get("provider").and_then(Value::as_str) == Some(provider.as_str())
    });
    if let Some(message) = upstream_provider_unavailable_message(provider_status, display) {
        return Err(WsErr(message, Some("invalid")));
    }
    let now = crate::todo::iso_now_ms();
    let coordinator_name = input
        .coordinator_name
        .clone()
        .unwrap_or_else(|| project_title.clone());
    let mut coord_thread: Option<String>;
    let mut automation_id: Option<String> = None;
    let mut revision = 1i64;
    let mut created_at = now.clone();
    if let Some(existing_config) = &existing {
        let existing_revision = cfg_get(existing_config, 9)
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0);
        if let Some(expected) = input.expected_revision {
            if expected != existing_revision {
                return Err(WsErr(
                    "Coordinator settings changed. Reload and retry.".into(),
                    Some("conflict"),
                ));
            }
        }
        coord_thread = cfg_get(existing_config, 0);
        automation_id = cfg_get(existing_config, 8);
        revision = existing_revision + 1;
        created_at = cfg_get(existing_config, 10).unwrap_or_else(|| now.clone());
    } else {
        coord_thread = conn
            .query_row(
                "SELECT thread_id FROM projection_threads WHERE project_id = ?1 AND deleted_at IS NULL \
                 AND (title = ?2 OR title = ?3) ORDER BY created_at ASC, thread_id ASC LIMIT 1",
                rusqlite::params![
                    &input.project_id,
                    &coordinator_name,
                    format!("{project_title} Coordinator")
                ],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| {
                mapped_service_error("Failed to list project threads.", err(error.to_string()))
            })?;
        if coord_thread.is_none() {
            let thread_id = crate::orchestration_engine::uuid_v4();
            let command = json!({
                "type": "thread.create",
                "commandId": crate::orchestration_engine::uuid_v4(),
                "threadId": thread_id,
                "projectId": input.project_id.clone(),
                "title": coordinator_name.clone(),
                "modelSelection": input.coordinator_model_selection.clone(),
                "runtimeMode": "approval-required",
                "interactionMode": "default",
                "envMode": "local",
                "branch": null,
                "worktreePath": null,
                "createdAt": now.clone(),
            });
            dispatch(&command).map_err(|error| {
                mapped_service_error("Failed to create coordinator thread.", error)
            })?;
            coord_thread = Some(thread_id);
        }
    }
    if automation_id.is_none() {
        if let Some(thread_id) = &coord_thread {
            automation_id = conn
                .query_row(
                    "SELECT automation_id FROM automation_definitions \
                     WHERE project_id = ?1 AND mode = 'heartbeat' \
                     AND json_extract(schedule_json, '$.type') = 'project-event' \
                     AND source_thread_id = ?2 LIMIT 1",
                    rusqlite::params![&input.project_id, thread_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| {
                    mapped_service_error(
                        "Failed to load project heartbeat.",
                        err(error.to_string()),
                    )
                })?;
        }
    }
    if let Some(Some(path)) = &input.library_path {
        if !library_path_is_absolute(path) || path.split(['/', '\\']).any(|s| s == "..") {
            return Err(WsErr(
                "libraryPath must be an absolute path without '..' segments.".into(),
                Some("invalid"),
            ));
        }
    }
    let pick_existing = |index: usize| -> Option<String> {
        existing.as_ref().and_then(|e| cfg_get(e, index))
    };
    let existing_provider_options = pick_existing(3).filter(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "null"
    });
    let existing_worker_routing = pick_existing(4).filter(|raw| {
        let trimmed = raw.trim();
        !trimmed.is_empty() && trimmed != "null"
    });
    let existing_goal = pick_existing(13);
    let existing_icon = pick_existing(14)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty());
    let existing_coordinator_icon = pick_existing(15)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty());
    let existing_coordinator_color = pick_existing(16)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty());
    let existing_library_path = pick_existing(18).filter(|raw| !raw.is_empty());
    let existing_library_remote = pick_existing(19).filter(|raw| !raw.is_empty());
    let limits_json = match &input.limits {
        Some(value) => value.to_string(),
        None => pick_existing(5).unwrap_or_else(|| new_hub_default_limits().to_string()),
    };
    let capture_enabled = input
        .capture_enabled
        .or_else(|| pick_existing(6).map(|value| value == "1"))
        .unwrap_or(true);
    let auto_memory_enabled = input
        .auto_memory_enabled
        .or_else(|| pick_existing(17).map(|value| value == "1"))
        .unwrap_or(false);
    let library_push_on_change = input
        .library_push_on_change
        .or_else(|| pick_existing(20).map(|value| value == "1"))
        .unwrap_or(false);
    let goal_value = match &input.goal {
        Some(value) => Some(value.clone()),
        None => existing_goal.filter(|raw| !raw.is_empty()),
    };
    let icon_value = match &input.icon {
        Some(value) => value.clone(),
        None => existing_icon,
    };
    let coordinator_icon_value = match &input.coordinator_icon {
        Some(value) => value.clone(),
        None => existing_coordinator_icon,
    };
    let coordinator_color_value = match &input.coordinator_color {
        Some(value) => value.clone(),
        None => existing_coordinator_color,
    };
    let library_path_value = match &input.library_path {
        Some(value) => value.clone(),
        None => existing_library_path.clone(),
    };
    let library_remote_value = match &input.library_remote_url {
        Some(value) => value.clone(),
        None => existing_library_remote,
    };
    let provider_options_value = match &input.coordinator_provider_options {
        Some(value) => Some(value.to_string()),
        None => existing_provider_options,
    };
    let worker_routing_value = match &input.worker_routing {
        Some(value) => Some(value.to_string()),
        None => existing_worker_routing,
    };
    let paused_automation_ids = pick_existing(23)
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_array)
        .map(|value| value.to_string())
        .unwrap_or_else(|| "[]".to_string());
    let mut c: Vec<Option<String>> = vec![None; 24];
    c[0] = coord_thread.clone();
    c[1] = Some(coordinator_name.clone());
    c[2] = Some(input.coordinator_model_selection.to_string());
    c[3] = provider_options_value;
    c[4] = worker_routing_value;
    c[5] = Some(limits_json);
    c[6] = Some(if capture_enabled { "1" } else { "0" }.to_string());
    c[7] = Some("1".into());
    c[8] = automation_id.clone();
    c[9] = Some(revision.to_string());
    c[10] = Some(created_at);
    c[11] = Some(now.clone());
    c[12] = None;
    c[13] = goal_value;
    c[14] = icon_value;
    c[15] = coordinator_icon_value;
    c[16] = coordinator_color_value;
    c[17] = Some(
        if auto_memory_enabled { "1" } else { "0" }.to_string(),
    );
    c[18] = library_path_value;
    c[19] = library_remote_value;
    c[20] = Some(
        if library_push_on_change { "1" } else { "0" }.to_string(),
    );
    c[21] = pick_existing(21);
    c[22] = pick_existing(22);
    c[23] = Some(paused_automation_ids);
    let library_path_move = match &input.library_path {
        None => None,
        Some(input_library_path) => {
            if *input_library_path == existing_library_path {
                None
            } else {
                Some((existing_library_path, input_library_path.clone()))
            }
        }
    };
    let expected_revision = existing
        .as_ref()
        .and_then(|e| cfg_get(e, 9).and_then(|raw| raw.parse().ok()));
    if let Some((existing_library_path, input_library_path)) = library_path_move {
        let _root_permit = acquire_library_root_lock(&input.project_id);
        let previous_root = resolve_library_root(&input.project_id, existing_library_path)
            .map_err(|error| {
                mapped_service_error("Failed to resolve the current library.", error)
            })?;
        let next_root = resolve_library_root(&input.project_id, input_library_path)
            .map_err(|error| mapped_service_error("Failed to resolve the new library.", error))?;
        validate_project_library_root(&next_root, &input.project_id, true).map_err(|error| {
            mapped_service_error("Failed to validate the new library path.", error)
        })?;
        {
            let _queue_permits = acquire_library_queue_locks(&[&previous_root, &next_root]);
            move_library_root(&previous_root, &next_root, &input.project_id).map_err(|error| {
                WsErr(
                    format!("Could not move the hub library: {}", error.0),
                    Some("invalid"),
                )
            })?;
        }
        save_config(conn, &input.project_id, &c, expected_revision).map_err(|error| {
            mapped_service_error("Failed to save coordinator configuration.", error)
        })?;
    } else {
        save_config(conn, &input.project_id, &c, expected_revision).map_err(|error| {
            mapped_service_error("Failed to save coordinator configuration.", error)
        })?;
    }
    let head_count: i64 = conn
        .query_row(
            "SELECT COUNT(1) FROM project_agent_document_heads WHERE project_id = ?1",
            [&input.project_id],
            |r| r.get(0),
        )
        .map_err(|error| {
            mapped_service_error("Failed to list project documents.", err(error.to_string()))
        })?;
    if head_count == 0 {
        let imported_instructions = input
            .imported_instructions
            .as_deref()
            .filter(|raw| !raw.trim().is_empty());
        for (path, content) in SEED_DOCUMENTS.iter().copied() {
            let content = if path == "instructions.md" {
                imported_instructions.unwrap_or(content)
            } else {
                content
            };
            write_system_document_at_revision(
                conn,
                &input.project_id,
                path,
                1,
                content,
                &now,
            )
            .map_err(|error| {
                mapped_service_error("Failed to materialize project document.", error)
            })?;
        }
        if imported_instructions.is_some() {
            append_activity_with_source(
                conn,
                &input.project_id,
                "document-written",
                "user",
                None,
                None,
                None,
                Some(json!({"path": "instructions.md"})),
                "Imported existing project instructions without overwriting newer server content.",
                &now,
            )
            .map_err(|error| {
                mapped_service_error("Failed to record project activity.", error)
            })?;
        }
        // index project threads into thread_index (existing approximation)
        let threads = group_thread_ids(conn, &input.project_id);
        let excluded: std::collections::HashSet<String> = {
            let mut set = std::collections::HashSet::new();
            if let Ok(mut query) = conn.prepare(
                "SELECT thread_id FROM project_agent_thread_index WHERE project_id = ?1 AND excluded = 1",
            ) {
                if let Ok(rows) = query.query_map([&input.project_id], |r| r.get::<_, String>(0)) {
                    set = rows.flatten().collect();
                }
            }
            set
        };
        let mut pending = 0i64;
        let mut summarized = 0i64;
        for (index, (thread_id, archived)) in threads.iter().enumerate() {
            let is_excluded = excluded.contains(thread_id);
            let covered = !is_excluded && index < 20;
            if covered {
                summarized += 1;
            } else if !is_excluded {
                pending += 1;
            }
            let status = if is_excluded {
                "skipped"
            } else if covered {
                "covered"
            } else {
                "pending"
            };
            let _ = conn.execute(
                "INSERT OR REPLACE INTO project_agent_thread_index \
                 (project_id, thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                rusqlite::params![
                    input.project_id,
                    thread_id,
                    if is_excluded { 1 } else { 0 },
                    if *archived { 1 } else { 0 },
                    status,
                    now,
                    if covered { Some(now.clone()) } else { None::<String> },
                ],
            );
        }
        conn.execute(
            "INSERT OR REPLACE INTO project_agent_digests \
             (project_id, summary, focus_items_json, pinned_focus_json, coverage_from_sequence, \
              coverage_to_sequence, historical_coverage, summarized_thread_count, \
              pending_thread_count, generation_state, generated_at, last_good_at, last_error) \
             VALUES (?1,'Coordinator is ready.','[]','[]',0,0,?2,?3,?4,'idle',?5,?5,NULL)",
            rusqlite::params![
                input.project_id,
                if pending > 0 { "partial" } else { "none" },
                summarized,
                pending,
                now,
            ],
        )
        .map_err(|error| {
            mapped_service_error(
                "Failed to store initial digest.",
                err(error.to_string()),
            )
        })?;
    }
    if let Some(thread_id) = &coord_thread {
        let message_id = welcome_message_id(thread_id);
        let has_message: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM projection_messages WHERE message_id = ?1",
                [message_id.as_str()],
                |r| r.get(0),
            )
            .map_err(|error| {
                mapped_service_error("Failed to load coordinator thread.", err(error.to_string()))
            })?;
        if has_message == 0 {
            let name = input.user_display_name.clone().unwrap_or_else(|| {
                let home = home_dir();
                let basename = home
                    .trim_end_matches(['/', '\\'])
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or("there")
                    .trim();
                if basename.is_empty() {
                    "there".to_string()
                } else {
                    basename.to_string()
                }
            });
            let default_text = format!(
                "Hi {name}, welcome to your new hub. I coordinate the work here: ask for whatever you need, and I'll either answer you directly or start threads to work on things in parallel.\n\nThreads do the work on their own. The Hub panel on the right shows which ones are working, which are done, and which need you. I'll keep an eye on what's running and post updates when something finishes or needs you. You can also ask me to change my instructions, add repositories, or send you scheduled updates."
            );
            let text = input.greeting.clone().unwrap_or(default_text);
            let command = json!({
                "type": "thread.messages.import",
                "commandId": crate::orchestration_engine::uuid_v4(),
                "threadId": thread_id,
                "messages": [{
                    "messageId": message_id,
                    "role": "assistant",
                    "text": text,
                    "createdAt": now,
                    "updatedAt": now
                }],
                "createdAt": now,
            });
            dispatch(&command).map_err(|error| {
                mapped_service_error("Failed to persist the coordinator greeting.", error)
            })?;
        }
    }
    if automation_id.is_none() {
        if let Some(thread_id) = &coord_thread {
            let automation = crate::orchestration_engine::uuid_v4();
            conn.execute(
                "INSERT INTO automation_definitions \
                 (automation_id, project_id, source_thread_id, name, prompt, schedule_json, \
                  enabled, next_run_at, model_selection_json, runtime_mode, interaction_mode, \
                  worktree_mode, mode, target_thread_id, stop_on_error, minimum_interval_seconds, \
                  max_runtime_seconds, retry_policy_json, misfire_policy, acknowledged_risks_json, \
                  iteration_count, created_at, updated_at, managed_by_project) \
                 VALUES (?1,?2,?3,?4,?5,?6,1,NULL,?7,'approval-required','default','auto',\
                  'heartbeat',?8,1,60,3600,'{\"type\":\"none\"}','coalesce','[]',0,?9,?9,1)",
                rusqlite::params![
                    automation,
                    input.project_id,
                    thread_id,
                    format!("{coordinator_name} events"),
                    PROJECT_BOT_HEARTBEAT_PROMPT,
                    json!({"type": "project-event", "projectId": input.project_id}).to_string(),
                    input.coordinator_model_selection.to_string(),
                    thread_id,
                    now,
                ],
            )
            .map_err(|error| {
                mapped_service_error(
                    "Failed to create project-event automation.",
                    err(error.to_string()),
                )
            })?;
            let mut linked = c.clone();
            linked[8] = Some(automation.clone());
            linked[9] = Some((revision + 1).to_string());
            linked[11] = Some(crate::todo::iso_now_ms());
            save_config(conn, &input.project_id, &linked, Some(revision)).map_err(|error| {
                mapped_service_error("Failed to link project automation.", error)
            })?;
        }
    }
    ensure_project_bot_playbook(conn, &input.project_id).map_err(|error| {
        mapped_service_error("Failed to refresh project bot playbook.", error)
    })?;
    let old_model = existing.as_ref().and_then(|e| cfg_get(e, 2));
    let old_model_normalized = old_model.as_ref().and_then(|raw| {
        serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|value| {
                crate::projects_provision::normalize_model_selection(&value).ok()
            })
    });
    let coordinator_model_changed = existing.is_some()
        && old_model_normalized.as_ref() != Some(&input.coordinator_model_selection);
    let latest_config = config_row(conn, &input.project_id)
        .map_err(|error| mapped_service_error("Failed to load project coordinator.", error))?
        .ok_or_else(|| {
            mapped_service_error(
                "Failed to load project coordinator.",
                err("Project Coordinator is not configured."),
            )
        })?;
    let latest_enabled = cfg_get(&latest_config, 7).as_deref() == Some("1");
    let latest_automation_id = cfg_get(&latest_config, 8).filter(|id| !id.is_empty());
    let latest_paused = cfg_get(&latest_config, 21).is_some();
    let latest_archived = cfg_get(&latest_config, 22).is_some();
    if coordinator_model_changed {
        if let Some(thread_id) = &coord_thread {
            let command = json!({
                "type": "thread.meta.update",
                "commandId": crate::orchestration_engine::uuid_v4(),
                "threadId": thread_id,
                "modelSelection": input.coordinator_model_selection.clone(),
                "createdAt": now,
            });
            let _ = dispatch(&command);
        }
        if let Some(automation) = latest_automation_id.as_deref() {
            let _ = update_automation_model_selection(
                conn,
                automation,
                &input.coordinator_model_selection,
                &now,
            );
        }
        let watches_workers = assigned_worker_thread_ids(conn, &input.project_id)
            .map(|ids| !ids.is_empty())
            .unwrap_or(false);
        if watches_workers
            && latest_enabled
            && !latest_paused
            && !latest_archived
            && let Some(automation) = latest_automation_id.as_deref()
        {
            let _ = run_automation_now_internal(conn, automation, &now);
        }
    }
    if let Some(automation) = latest_automation_id.as_deref() {
        let _ = ensure_project_bot_heartbeat(conn, &input.project_id, automation, &now);
    }
    append_activity(
        conn,
        &input.project_id,
        "config-updated",
        "user",
        None,
        None,
        None,
        if existing.is_some() {
            "Updated Project Coordinator settings."
        } else {
            "Configured Project Coordinator."
        },
        &now,
    )
    .map_err(|error| mapped_service_error("Failed to record project activity.", error))?;
    let overview = build_overview(conn, &input.project_id, None)?;
    save_receipt_row(
        conn,
        &input.request_id,
        &input.project_id,
        "configure",
        &overview,
    )
    .map_err(|error| {
        mapped_service_error(
            "Failed to persist request receipt.",
            err(error.to_string()),
        )
    })?;
    Ok(overview)
}

fn configure(payload: &Value) -> Result<Value, WsErr> {
    let input = parse_configure_input(payload)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to save coordinator configuration."))?;
    let principal = ProjectAgentThreadPrincipal {
        kind: "user".to_string(),
        project_id: String::new(),
        task_id: None,
    };
    configure_with_principal(&conn, &input, &principal)
}

fn export_documents(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let copy = open_state_copy().ok_or_else(|| err("Failed to load hub."))?;
    let conn = &copy.conn;
    require_hub_project(conn, &project_id)?;
    let paths = payload["logicalPaths"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if paths.len() > 50 {
        return Err(err("Export at most 50 documents at a time."));
    }
    let dest_root = payload["destinationDirectory"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let dest_abs = std::fs::canonicalize(&dest_root).unwrap_or_else(|_| PathBuf::from(&dest_root));
    let mut exported: Vec<Value> = Vec::new();
    for raw in paths {
        let logical = normalize_doc_path(raw.as_str().unwrap_or(""))?;
        let content: Option<String> = conn
            .query_row(
                "SELECT content FROM project_agent_documents \
                 WHERE project_id = ?1 AND logical_path = ?2 ORDER BY revision DESC LIMIT 1",
                rusqlite::params![&project_id, &logical],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| err(e.to_string()))?;
        let Some(content) = content else { continue };
        let dest = dest_abs.join(&logical);
        if !dest.starts_with(&dest_abs) {
            return Err(err("Export destination escaped the chosen directory."));
        }
        if let Some(p) = dest.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(&dest, &content).map_err(|_| err("Failed to export project document."))?;
        exported.push(Value::String(dest.to_string_lossy().to_string()));
    }
    Ok(json!({"exportedPaths": exported}))
}

fn restart_coordinator(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let request_id = payload["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to restart the coordinator."))?;
    if let Some(r) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(r);
    }
    require_hub_project(&conn, &project_id)?;
    let cfg = config_row(&conn, &project_id)?
        .ok_or_else(|| err("Project Coordinator is not configured."))?;
    if cfg_get(&cfg, 21).is_some() || cfg_get(&cfg, 22).is_some() {
        return Err(err(
            "Resume or unarchive the hub before restarting its coordinator.",
        ));
    }
    if let Some(ct) = cfg_get(&cfg, 0) {
        dispatch_thread("thread.session.stop", &ct);
    }
    append_activity(
        &conn,
        &project_id,
        "config-updated",
        "user",
        None,
        None,
        None,
        "Restarted coordinator.",
        &crate::todo::iso_now_ms(),
    )?;
    let overview = overview_for(&conn, &project_id)?;
    store_receipt(
        &conn,
        &request_id,
        &project_id,
        "restartCoordinator",
        &overview,
    );
    Ok(overview)
}

fn delete_group(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let request_id = payload["requestId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to delete the hub."))?;
    if let Some(r) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(r);
    }
    require_hub_project(&conn, &project_id)?;
    let (title, workspace_root): (String, String) = conn
        .query_row(
            "SELECT title, workspace_root FROM projection_projects WHERE project_id = ?1",
            [&project_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or_default();
    let confirm = payload["confirmName"].as_str().unwrap_or_default().trim();
    if confirm != title.trim() {
        return Err(err("Type the hub's name exactly to confirm deletion."));
    }
    let _library_root_permit = acquire_library_root_lock(&project_id);
    let config = config_row(&conn, &project_id).ok().flatten();
    let library_path = config.as_ref().and_then(|c| cfg_get(c, 18));
    let library_is_custom = library_path.is_some();
    let library_root = resolve_library_root(&project_id, library_path)?;
    if !library_is_custom {
        validate_project_library_root(&library_root, &project_id, false)
            .map_err(|_| err("Failed to resolve the hub library."))?;
    }
    let coord = config.as_ref().and_then(|c| cfg_get(c, 0));
    if payload["requireEmpty"].as_bool() == Some(true) {
        let mut has_non_coordinator_work = false;
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id FROM projection_threads WHERE project_id = ?1 AND deleted_at IS NULL",
        ) {
            if let Ok(rows) = stmt.query_map([&project_id], |r| r.get::<_, String>(0)) {
                for thread_id in rows.flatten() {
                    if Some(&thread_id) != coord.as_ref() {
                        has_non_coordinator_work = true;
                    }
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id FROM project_agent_thread_index WHERE project_id = ?1",
        ) {
            if let Ok(rows) = stmt.query_map([&project_id], |r| r.get::<_, String>(0)) {
                for thread_id in rows.flatten() {
                    if Some(&thread_id) != coord.as_ref() {
                        has_non_coordinator_work = true;
                    }
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT thread_id FROM project_agent_managed_workers WHERE project_id = ?1",
        ) {
            if let Ok(rows) = stmt.query_map([&project_id], |r| r.get::<_, String>(0)) {
                for thread_id in rows.flatten() {
                    if Some(&thread_id) != coord.as_ref() {
                        has_non_coordinator_work = true;
                    }
                }
            }
        }
        let tasks: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM project_agent_tasks WHERE project_id = ?1",
                [&project_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_non_coordinator_work || tasks > 0 {
            return Err(hub_no_longer_empty_error());
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT logical_path, content_hash FROM project_agent_document_heads WHERE project_id = ?1",
        ) {
            if let Ok(rows) = stmt.query_map([&project_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }) {
                for row in rows.flatten() {
                    if !is_pristine_seed_document(&row.0, &row.1) {
                        return Err(hub_no_longer_empty_error());
                    }
                }
            }
        }
        if !library_is_empty(&library_root)? {
            return Err(hub_no_longer_empty_error());
        }
    }
    // Threads first; upstream aborts the hub delete on the first failure so
    // the coordinator data is not torn down while a member is still alive.
    if let Some(ct) = &coord {
        dispatch_thread_result("thread.delete", ct)
            .map_err(|_| err("Failed to update hub threads."))?;
    }
    for (tid, _) in group_thread_ids(&conn, &project_id) {
        if Some(&tid) != coord.as_ref() {
            dispatch_thread_result("thread.delete", &tid)
                .map_err(|_| err("Failed to update hub threads."))?;
        }
    }
    // The project row goes away before hub-local state. This keeps a failed
    // project deletion from leaving a half-stripped hub behind.
    crate::orchestration_engine::handle(
        "orchestration.dispatchCommand",
        &json!({
            "type": "project.delete",
            "commandId": crate::orchestration_engine::uuid_v4(),
            "projectId": project_id,
            "createdAt": crate::todo::iso_now_ms(),
        }),
    )
    .map_err(|_| err("Failed to delete the hub project."))?;
    for t in [
        "project_agent_configs",
        "project_agent_tasks",
        "project_agent_task_dependencies",
        "project_agent_goals",
        "project_agent_activity",
        "project_agent_receipts",
        "project_agent_linked_projects",
        "project_agent_digests",
        "project_agent_thread_index",
        "project_agent_documents",
        "project_agent_document_heads",
        "project_agent_evidence",
        "project_agent_memory_index",
        "project_agent_managed_workers",
    ] {
        let _ = conn.execute(
            &format!("DELETE FROM {t} WHERE project_id = ?1"),
            [&project_id],
        );
    }
    let _ = conn.execute(
        "DELETE FROM automation_definitions WHERE project_id = ?1",
        [&project_id],
    );
    let mut library_left_on_disk: Option<String> = None;
    if library_is_custom {
        if library_root.exists() {
            library_left_on_disk = Some(library_root.to_string_lossy().to_string());
        }
    } else if library_root.exists() && !move_library_to_trash(&library_root) {
        library_left_on_disk = Some(library_root.to_string_lossy().to_string());
    }
    // The project-context mirror is app-owned state. Only the managed library
    // is offered a trash move first; the mirror itself is removed in place.
    let mirror_root = PathBuf::from(state_dir())
        .join("project-context")
        .join(&project_id);
    if mirror_root.exists() {
        std::fs::remove_dir_all(&mirror_root)
            .map_err(|_| err("Failed to remove hub context files."))?;
    }
    let (_, _, _, groups_root) = crate::server_lifecycle::canonical_workspace_roots();
    let cleanup = crate::workspace_scaffold::cleanup_group_workspace_root(
        &workspace_root,
        &groups_root.to_string_lossy(),
    );
    let mut result = json!({
        "deletedProjectId": project_id,
        "libraryLeftOnDiskPath": library_left_on_disk,
        "workspaceLeftOnDiskPath": Value::Null,
    });
    if cleanup.status == "kept" {
        result["workspaceLeftOnDiskPath"] = json!(cleanup.workspace_root);
    }
    store_receipt(&conn, &request_id, &project_id, "deleteGroup", &result);
    Ok(result)
}

fn library_path_is_absolute(value: &str) -> bool {
    if cfg!(windows) {
        if value.starts_with('/') || value.starts_with('\\') {
            return true;
        }
        let bytes = value.as_bytes();
        bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
    } else {
        value.starts_with('/')
    }
}

fn resolve_library_root(project_id: &str, library_path: Option<String>) -> Result<PathBuf, WsErr> {
    if let Some(lp) = library_path {
        if !library_path_is_absolute(&lp) || lp.split(['/', '\\']).any(|s| s == "..") {
            return Err(err(
                "libraryPath must be an absolute path without '..' segments.",
            ));
        }
        return Ok(lexically_normalize_path(&PathBuf::from(lp)));
    }
    Ok(PathBuf::from(state_dir())
        .join("project-context")
        .join(project_id)
        .join("library"))
}

fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn canonicalize_library_location(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return crate::server_lifecycle::normalize_real_path(real);
    }
    let text = if cfg!(windows) {
        path.to_string_lossy().replace('/', "\\")
    } else {
        path.to_string_lossy().to_string()
    };
    let single_rooted_windows_path = cfg!(windows)
        && text.starts_with('\\')
        && !text.starts_with("\\\\");
    if single_rooted_windows_path {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let cwd = crate::server_lifecycle::normalize_real_path(cwd)
            .to_string_lossy()
            .replace('/', "\\");
        if cwd.as_bytes().len() > 2 && cwd.as_bytes()[1] == b':' {
            let drive = &cwd[..2];
            let rest = text.trim_start_matches('\\');
            return lexically_normalize_path(&PathBuf::from(format!(
                "{drive}\\{rest}"
            )));
        }
    }
    if library_path_is_absolute(&text) {
        lexically_normalize_path(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        lexically_normalize_path(&cwd.join(path))
    }
}

fn library_path_compare_key(path: &Path) -> Vec<String> {
    lexically_normalize_path(path)
        .components()
        .filter_map(|component| match component {
            Component::Prefix(prefix) => Some(
                format!("prefix:{}", prefix.as_os_str().to_string_lossy()).to_lowercase(),
            ),
            Component::RootDir => Some("root".to_string()),
            Component::Normal(part) => {
                let part = part.to_string_lossy().to_string();
                Some(if cfg!(windows) {
                    part.to_lowercase()
                } else {
                    part
                })
            }
            Component::CurDir | Component::ParentDir => None,
        })
        .collect()
}

fn library_path_normal_components(path: &Path) -> Vec<String> {
    lexically_normalize_path(path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect()
}

fn same_library_path(left: &Path, right: &Path) -> bool {
    library_path_compare_key(left) == library_path_compare_key(right)
}

fn library_path_contains(root: &Path, candidate: &Path) -> bool {
    let root_key = library_path_compare_key(root);
    let candidate_key = library_path_compare_key(candidate);
    candidate_key.len() >= root_key.len() && candidate_key.starts_with(&root_key)
}

fn library_path_first_child_segment(root: &Path, candidate: &Path) -> Option<Option<String>> {
    if !library_path_contains(root, candidate) {
        return None;
    }
    let root_len = library_path_normal_components(root).len();
    let candidate_parts = library_path_normal_components(candidate);
    if candidate_parts.len() == root_len {
        Some(None)
    } else {
        candidate_parts.get(root_len).cloned().map(Some)
    }
}

fn read_library_marker_owner(root: &Path) -> Option<Option<String>> {
    let text = std::fs::read_to_string(root.join(".synara-library")).ok()?;
    let mut lines = text.split('\n');
    if lines.next() != Some("synara-library") {
        return None;
    }
    Some(
        lines
            .next()
            .map(str::trim)
            .filter(|owner| !owner.is_empty())
            .map(str::to_string),
    )
}

fn validate_library_root_location_at(
    root: &Path,
    state_dir_path: &Path,
    groups_workspace_root: &Path,
    studio_workspace_root: &Path,
    is_custom_path: bool,
    project_id: &str,
) -> Result<(), WsErr> {
    let display = root.to_string_lossy().to_string();
    let real_root = canonicalize_library_location(root);
    let real_state_dir = canonicalize_library_location(state_dir_path);
    if same_library_path(&real_root, &real_state_dir)
        || library_path_contains(&real_root, &real_state_dir)
    {
        return Err(err(format!(
            "Library path \"{display}\" cannot be the state directory or one of its ancestors."
        )));
    }
    if is_custom_path {
        for allowed in [groups_workspace_root, studio_workspace_root] {
            let real_allowed = canonicalize_library_location(allowed);
            let parent_is_allowed = real_root
                .parent()
                .is_some_and(|parent| same_library_path(parent, &real_allowed));
            if same_library_path(&real_root, &real_allowed) || parent_is_allowed {
                return Err(err(format!(
                    "Library path \"{display}\" cannot be a workspace folder."
                )));
            }
        }
        let real_context_home = canonicalize_library_location(&state_dir_path.join("project-context"));
        if let Some(first_segment) = library_path_first_child_segment(&real_context_home, &real_root) {
            if first_segment.is_none() || first_segment.as_deref() != Some(project_id) {
                return Err(err(format!(
                    "Library path \"{display}\" is inside another hub's managed area."
                )));
            }
        }
    }
    let stat = match std::fs::metadata(&real_root) {
        Ok(stat) => Some(stat),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            return Err(err("Failed to inspect the library path."));
        }
    };
    let Some(stat) = stat else {
        return Ok(());
    };
    if !stat.is_dir() {
        return Err(err(format!(
            "Library path \"{display}\" is not a directory."
        )));
    }
    if let Some(owner) = read_library_marker_owner(&real_root) {
        if owner.as_deref().is_some_and(|owner| owner != project_id) {
            return Err(err(format!(
                "Library path \"{display}\" already belongs to another hub."
            )));
        }
        return Ok(());
    }
    if real_root.join(".git").exists() {
        if !is_custom_path {
            return Ok(());
        }
        return Err(err(format!(
            "Library path \"{display}\" is a git repository that was not created by Synara."
        )));
    }
    let mut entries = std::fs::read_dir(&real_root)
        .map_err(|_| err("Failed to inspect the library path."))?;
    if entries.next().is_some() {
        return Err(err(format!(
            "Library path \"{display}\" is not empty; pick an empty folder or a Synara-managed location."
        )));
    }
    Ok(())
}

fn validate_project_library_root(
    root: &Path,
    project_id: &str,
    is_custom_path: bool,
) -> Result<(), WsErr> {
    let (_, _, studio_workspace_root, groups_workspace_root) =
        crate::server_lifecycle::canonical_workspace_roots();
    validate_library_root_location_at(
        root,
        Path::new(&state_dir()),
        &groups_workspace_root,
        &studio_workspace_root,
        is_custom_path,
        project_id,
    )
}

fn library_root(conn: &Connection, project_id: &str) -> Result<PathBuf, WsErr> {
    let cfg = config_row(conn, project_id)?;
    let library_path = cfg.as_ref().and_then(|c| cfg_get(c, 18));
    let is_custom = library_path.is_some();
    let root = resolve_library_root(project_id, library_path)?;
    validate_project_library_root(&root, project_id, is_custom)
        .map_err(|_| err("Failed to resolve the hub library."))?;
    Ok(root)
}

fn copy_library_entry(source: &Path, target: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        let link_target = std::fs::read_link(source)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        #[cfg(windows)]
        {
            let target_is_directory = std::fs::metadata(source)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false);
            if target_is_directory {
                std::os::windows::fs::symlink_dir(&link_target, target)?;
            } else {
                std::os::windows::fs::symlink_file(&link_target, target)?;
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&link_target, target)?;
        }
        return Ok(());
    }
    if metadata.is_dir() {
        std::fs::create_dir_all(target)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_library_entry(&entry.path(), &target.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if metadata.is_file() {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(source, target)?;
    }
    Ok(())
}

fn move_library_root(
    from_root: &Path,
    to_root: &Path,
    project_id: &str,
) -> Result<bool, WsErr> {
    let from_root = lexically_normalize_path(from_root);
    let to_root = lexically_normalize_path(to_root);
    if same_library_path(&from_root, &to_root) {
        return Ok(false);
    }
    let from_real = canonicalize_library_location(&from_root);
    let to_real = canonicalize_library_location(&to_root);
    if same_library_path(&from_real, &to_real) {
        return Ok(false);
    }
    if library_path_contains(&from_root, &to_root) {
        return Err(err(format!(
            "Library destination \"{}\" is nested inside the current library.",
            to_root.display()
        )));
    }
    if to_root.exists() {
        if to_root.join(".git").exists() {
            if let Some(owner) = read_library_marker_owner(&to_root) {
                if owner.as_deref().is_some_and(|owner| owner != project_id) {
                    return Err(err(format!(
                        "Library destination \"{}\" already belongs to another hub.",
                        to_root.display()
                    )));
                }
                return Ok(true);
            }
            return Err(err(format!(
                "Library destination \"{}\" is a git repository that was not created by Synara.",
                to_root.display()
            )));
        }
        let mut entries = std::fs::read_dir(&to_root)
            .map_err(|_| err("Failed to inspect the destination library."))?;
        if entries.next().is_some() {
            return Err(err(format!(
                "Library destination \"{}\" already exists and is not empty.",
                to_root.display()
            )));
        }
    }
    if !from_root.exists() {
        return Ok(false);
    }
    copy_library_entry(&from_root, &to_root)
        .map_err(|_| err(format!("Failed to copy the library to \"{}\".", to_root.display())))?;
    if from_root.join(".git").exists() && !to_root.join(".git").exists() {
        return Err(err(format!(
            "Library copy at \"{}\" is missing its git metadata; the move was not applied.",
            to_root.display()
        )));
    }
    Ok(true)
}

fn move_library_to_trash(root: &PathBuf) -> bool {
    let configured = std::env::var("SYNARA_TRASH_DIR")
        .ok()
        .filter(|path| !path.trim().is_empty());
    let trash = configured.map(PathBuf::from).or_else(|| {
        if cfg!(windows) {
            None
        } else if cfg!(target_os = "macos") {
            Some(PathBuf::from(home_dir()).join(".Trash"))
        } else {
            Some(
                PathBuf::from(home_dir())
                    .join(".local")
                    .join("share")
                    .join("Trash")
                    .join("files"),
            )
        }
    });
    let Some(trash) = trash else {
        return false;
    };
    if std::fs::create_dir_all(&trash).is_err() {
        return false;
    }
    let basename = root
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "library".to_string());
    let suffix = crate::orchestration_engine::uuid_v4()
        .chars()
        .take(8)
        .collect::<String>();
    std::fs::rename(root, trash.join(format!("{basename}-{suffix}"))).is_ok()
}

fn run_git(root: &PathBuf, args: &[&str]) -> Result<String, WsErr> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Synara Library")
        .env("GIT_AUTHOR_EMAIL", "library@synara.local")
        .env("GIT_COMMITTER_NAME", "Synara Library")
        .env("GIT_COMMITTER_EMAIL", "library@synara.local")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(|e| err(e.to_string()))?;
    if !out.status.success() {
        return Err(err(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn redact_remote_urls_in_text(text: &str) -> String {
    Regex::new(r"(https?|ssh)://[^/\s@]+@")
        .unwrap()
        .replace_all(text, "$1://")
        .to_string()
}

fn valid_library_remote_url(url: &str) -> bool {
    Regex::new(r"^(https|ssh)://\S+$|^git@[A-Za-z0-9._-]+:\S+$")
        .unwrap()
        .is_match(url)
}

fn iso_timestamp_millis_library(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn unix_time_millis_library() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct LibraryPushRecord {
    at: String,
    error: Option<String>,
    fail_count: i64,
}

fn library_push_record_path(root: &Path) -> PathBuf {
    root.join(".git").join("synara-push-status.json")
}

fn read_library_push_record(root: &Path) -> Option<LibraryPushRecord> {
    let text = std::fs::read_to_string(library_push_record_path(root)).ok()?;
    let value = serde_json::from_str::<Value>(&text).ok()?;
    let at = value.get("at")?.as_str()?.to_string();
    Some(LibraryPushRecord {
        at,
        error: value
            .get("error")
            .and_then(|error| error.as_str().map(str::to_string)),
        fail_count: value.get("failCount").and_then(Value::as_i64).unwrap_or(0),
    })
}

fn write_library_push_record(root: &Path, error: Option<String>, fail_count: i64) {
    let record = json!({
        "at": crate::todo::iso_now_ms(),
        "error": error,
        "failCount": fail_count,
    });
    let _ = std::fs::write(
        library_push_record_path(root),
        serde_json::to_string(&record).unwrap_or_default(),
    );
}

fn run_library_push_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = std::process::Command::new("git");
    command
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Synara Library")
        .env("GIT_AUTHOR_EMAIL", "library@synara.local")
        .env("GIT_COMMITTER_NAME", "Synara Library")
        .env("GIT_COMMITTER_EMAIL", "library@synara.local")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=10")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = crate::process_command::run_command_capture_with_timeout(
        command,
        std::time::Duration::from_secs(20),
        None,
        crate::process_command::CliCommandOptions::default(),
    )
    .map_err(|error| error.message().to_string())?;
    if output.timed_out {
        return Err(format!(
            "git {} timed out after 20000ms",
            args.first().copied().unwrap_or("command")
        ));
    }
    if output.code != 0 {
        let detail = if output.stderr.trim().is_empty() {
            output.stdout.trim()
        } else {
            output.stderr.trim()
        };
        return Err(if detail.is_empty() {
            format!("git {} exited with code {}", args.first().copied().unwrap_or("command"), output.code)
        } else {
            detail.to_string()
        });
    }
    Ok(output.stdout.trim_end().to_string())
}

fn push_library_if_configured(root: &Path, remote_url: Option<String>, push_on_change: bool) {
    let Some(remote_url) = remote_url.filter(|_| push_on_change) else {
        return;
    };
    if !valid_library_remote_url(&remote_url) {
        write_library_push_record(
            root,
            Some(
                "The library remote URL must start with https:// or ssh:// or use git@host:path form."
                    .to_string(),
            ),
            1,
        );
        return;
    }
    if let Some(previous) = read_library_push_record(root) {
        if previous.error.is_some() && previous.fail_count > 0 {
            if let Some(at) = iso_timestamp_millis_library(&previous.at) {
                let backoff = (30_000i64.saturating_mul(previous.fail_count)).min(10 * 60_000);
                if unix_time_millis_library() - at < backoff {
                    return;
                }
            }
        }
    }
    let outcome = (|| -> Result<(), String> {
        let remotes = run_library_push_git(root, &["remote"])?;
        if remotes.lines().any(|remote| remote == "synara-library") {
            run_library_push_git(root, &["remote", "set-url", "synara-library", &remote_url])?;
        } else {
            run_library_push_git(root, &["remote", "add", "synara-library", &remote_url])?;
        }
        run_library_push_git(root, &["push", "--set-upstream", "synara-library", "main"])?;
        Ok(())
    })();
    match outcome {
        Ok(()) => write_library_push_record(root, None, 0),
        Err(cause) => {
            let redacted = redact_remote_urls_in_text(&cause);
            let latest = read_library_push_record(root);
            let fail_count = latest
                .as_ref()
                .filter(|record| record.error.is_some())
                .map(|record| record.fail_count)
                .unwrap_or(0)
                + 1;
            write_library_push_record(root, Some(redacted), fail_count);
        }
    }
}

fn push_library_in_background(root: &Path, remote_url: Option<String>, push_on_change: bool) {
    if remote_url.is_none() || !push_on_change {
        return;
    }
    let root = root.to_path_buf();
    std::thread::spawn(move || {
        let _queue_permit = acquire_library_queue_lock(&root);
        push_library_if_configured(&root, remote_url, push_on_change);
    });
}

fn write_library_marker(root: &PathBuf, project_id: &str) {
    let _ = std::fs::write(
        root.join(".synara-library"),
        format!("synara-library\n{project_id}\n"),
    );
}

fn ensure_library_repo(root: &PathBuf, managed: bool, project_id: &str) -> Result<(), WsErr> {
    let _ = std::fs::create_dir_all(root);
    if root.join(".git").exists() {
        let marker = std::fs::read_to_string(root.join(".synara-library")).ok();
        match marker {
            Some(text) => {
                let mut lines = text.split('\n');
                if lines.next() != Some("synara-library") {
                    if !managed {
                        return Err(err(format!(
                            "Library root \"{}\" is a git repository that was not created by Synara.",
                            root.display()
                        )));
                    }
                    write_library_marker(root, project_id);
                    return Ok(());
                }
                let owner = lines.next().map(|s| s.trim()).unwrap_or("");
                if !owner.is_empty() && owner != project_id {
                    return Err(err(format!(
                        "Library root \"{}\" already belongs to another hub.",
                        root.display()
                    )));
                }
                if owner.is_empty() {
                    write_library_marker(root, project_id);
                }
                return Ok(());
            }
            None => {
                if !managed {
                    return Err(err(format!(
                        "Library root \"{}\" is a git repository that was not created by Synara.",
                        root.display()
                    )));
                }
                write_library_marker(root, project_id);
                return Ok(());
            }
        }
    }
    run_git(root, &["init"])?;
    run_git(root, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    let _ = std::fs::create_dir_all(root.join("Artifacts"));
    let _ = std::fs::write(root.join("Artifacts").join(".gitkeep"), "");
    let _ = std::fs::write(root.join(".gitignore"), ".DS_Store\nThumbs.db\n");
    let _ = std::fs::write(
        root.join(".gitattributes"),
        "*.png binary\n*.jpg binary\n*.jpeg binary\n*.gif binary\n*.webp binary\n*.bmp binary\n*.ico binary\n*.pdf binary\n*.zip binary\n*.tar binary\n*.gz binary\n*.7z binary\n*.mp4 binary\n*.mp3 binary\n*.wav binary\n",
    );
    write_library_marker(root, project_id);
    commit_library_change(root, "Initialize library")?;
    Ok(())
}

fn commit_library_change(root: &PathBuf, message: &str) -> Result<Value, WsErr> {
    run_git(root, &["add", "-A"])?;
    let staged = run_git(root, &["diff", "--cached", "--name-only"])?;
    if !staged.is_empty() {
        run_git(
            root,
            &[
                "-c",
                "user.name=Synara Library",
                "-c",
                "user.email=library@synara.local",
                "commit",
                "-m",
                message,
            ],
        )?;
    }
    let sha = run_git(root, &["rev-parse", "HEAD"])?;
    Ok(json!({ "commitSha": sha }))
}

fn normalize_library_path(raw: &str) -> Result<String, WsErr> {
    let normalized = normalize_doc_path(raw).map_err(|_| {
        err(format!(
            "Library path \"{raw}\" is not a valid relative path."
        ))
    })?;
    const RESERVED: [&str; 6] = [
        ".ds_store",
        "thumbs.db",
        ".gitkeep",
        ".gitignore",
        ".gitattributes",
        ".synara-library",
    ];
    for seg in normalized.split('/') {
        if seg.eq_ignore_ascii_case(".git") {
            return Err(err("Library paths cannot address repository metadata."));
        }
        if RESERVED.iter().any(|r| seg.eq_ignore_ascii_case(r)) {
            return Err(err(format!(
                "Library path \"{raw}\" is reserved for Synara."
            )));
        }
    }
    Ok(normalized)
}

fn realpath_normalized(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(crate::server_lifecycle::normalize_real_path)
}

fn library_normal_os_components(path: &Path) -> Vec<std::ffi::OsString> {
    lexically_normalize_path(path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect()
}

fn library_relative_components(root: &Path, target: &Path) -> Option<Vec<std::ffi::OsString>> {
    if !library_path_contains(root, target) {
        return None;
    }
    let root_len = library_normal_os_components(root).len();
    let target_parts = library_normal_os_components(target);
    if target_parts.len() < root_len {
        return None;
    }
    Some(target_parts[root_len..].to_vec())
}

fn resolve_real_path_within_library_root(
    root: &Path,
    target: &Path,
) -> std::io::Result<Option<PathBuf>> {
    let real_root = realpath_normalized(root)?;
    let real_target = realpath_normalized(target)?;
    Ok(library_path_contains(&real_root, &real_target).then_some(real_target))
}

fn resolve_real_path_for_create_within_library_root(
    root: &Path,
    target: &Path,
) -> std::io::Result<Option<PathBuf>> {
    let lexical_root = lexically_normalize_path(root);
    let lexical_target = lexically_normalize_path(target);
    if !library_path_contains(&lexical_root, &lexical_target) {
        return Ok(None);
    }
    let real_root = realpath_normalized(&lexical_root)?;
    let components = library_relative_components(&lexical_root, &lexical_target).unwrap_or_default();
    let mut current_path = real_root.clone();
    let mut index = 0usize;
    while index < components.len() {
        let candidate_path = current_path.join(&components[index]);
        match realpath_normalized(&candidate_path) {
            Ok(real_candidate) => {
                if !library_path_contains(&real_root, &real_candidate) {
                    return Ok(None);
                }
                current_path = real_candidate;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&candidate_path) {
                    Ok(_) => return Err(error),
                    Err(lstat_error) if lstat_error.kind() == std::io::ErrorKind::NotFound => {
                        let mut unresolved_path = current_path.clone();
                        for component in &components[index..] {
                            unresolved_path.push(component);
                        }
                        return Ok(library_path_contains(&real_root, &unresolved_path)
                            .then_some(unresolved_path));
                    }
                    Err(lstat_error) => return Err(lstat_error),
                }
            }
            Err(error) => return Err(error),
        }
        index += 1;
    }
    Ok(Some(current_path))
}

fn prepare_real_path_for_write_within_library_root(
    root: &Path,
    target: &Path,
) -> std::io::Result<Option<PathBuf>> {
    let lexical_root = lexically_normalize_path(root);
    let lexical_target = lexically_normalize_path(target);
    if !library_path_contains(&lexical_root, &lexical_target) {
        return Ok(None);
    }
    let real_root = realpath_normalized(&lexical_root)?;
    let mut components = library_relative_components(&lexical_root, &lexical_target).unwrap_or_default();
    let target_name = components.pop();
    let mut current_path = real_root.clone();
    for component in components {
        let candidate_path = current_path.join(component);
        let real_candidate = match realpath_normalized(&candidate_path) {
            Ok(real_candidate) => real_candidate,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&candidate_path) {
                    Ok(_) => return Err(error),
                    Err(lstat_error) if lstat_error.kind() == std::io::ErrorKind::NotFound => {
                        if let Err(mkdir_error) = std::fs::create_dir(&candidate_path) {
                            if mkdir_error.kind() != std::io::ErrorKind::AlreadyExists {
                                return Err(mkdir_error);
                            }
                        }
                    }
                    Err(lstat_error) => return Err(lstat_error),
                }
                realpath_normalized(&candidate_path)?
            }
            Err(error) => return Err(error),
        };
        if !library_path_contains(&real_root, &real_candidate) {
            return Ok(None);
        }
        if !std::fs::metadata(&real_candidate)?.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                format!("Workspace write parent is not a directory: {}", candidate_path.display()),
            ));
        }
        current_path = real_candidate;
    }
    let Some(target_name) = target_name else {
        return Ok(Some(current_path));
    };
    resolve_real_path_for_create_within_library_root(&real_root, &current_path.join(target_name))
}

fn library_candidate(root: &Path, normalized: &str) -> PathBuf {
    normalized
        .split('/')
        .filter(|segment| !segment.is_empty())
        .fold(root.to_path_buf(), |path, segment| path.join(segment))
}

fn library_could_not_resolve(display: &str) -> WsErr {
    err(format!("Could not resolve \"{display}\" inside the library."))
}

fn library_escapes_root(display: &str) -> WsErr {
    err(format!("Library path \"{display}\" escapes the library root."))
}

fn reject_library_git_metadata(root: &Path, resolved: &Path, display: &str) -> Result<PathBuf, WsErr> {
    let real_root = realpath_normalized(root)
        .map_err(|_| err("Could not resolve the library root."))?;
    let relative = resolved.strip_prefix(&real_root).unwrap_or(resolved);
    if relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy()),
            _ => None,
        })
        .any(|segment| segment.eq_ignore_ascii_case(".git"))
    {
        return Err(err(format!(
            "Library path \"{display}\" addresses repository metadata."
        )));
    }
    Ok(resolved.to_path_buf())
}

fn resolve_library_dir(root: &Path, normalized: &str) -> Result<PathBuf, WsErr> {
    let display = if normalized.is_empty() { "." } else { normalized };
    let candidate = library_candidate(root, normalized);
    let resolved = resolve_real_path_within_library_root(root, &candidate)
        .map_err(|_| library_could_not_resolve(display))?
        .ok_or_else(|| library_escapes_root(display))?;
    let resolved = reject_library_git_metadata(root, &resolved, display)?;
    let stat = std::fs::metadata(&resolved).map_err(|_| {
        err(format!("Library path \"{display}\" was not found."))
    })?;
    if !stat.is_dir() {
        return Err(err(format!(
            "Library path \"{normalized}\" is not a directory."
        )));
    }
    Ok(resolved)
}

fn resolve_library_target(root: &Path, normalized: &str) -> Result<PathBuf, WsErr> {
    let candidate = library_candidate(root, normalized);
    let resolved = resolve_real_path_within_library_root(root, &candidate)
        .map_err(|_| library_could_not_resolve(normalized))?
        .ok_or_else(|| library_escapes_root(normalized))?;
    reject_library_git_metadata(root, &resolved, normalized)
}

fn resolve_library_create_target(root: &Path, normalized: &str) -> Result<PathBuf, WsErr> {
    let candidate = library_candidate(root, normalized);
    let resolved = resolve_real_path_for_create_within_library_root(root, &candidate)
        .map_err(|_| library_could_not_resolve(normalized))?
        .ok_or_else(|| library_escapes_root(normalized))?;
    reject_library_git_metadata(root, &resolved, normalized)
}

fn resolve_library_write_target(root: &Path, normalized: &str) -> Result<PathBuf, WsErr> {
    let candidate = library_candidate(root, normalized);
    let resolved = prepare_real_path_for_write_within_library_root(root, &candidate)
        .map_err(|_| library_could_not_resolve(normalized))?
        .ok_or_else(|| library_escapes_root(normalized))?;
    reject_library_git_metadata(root, &resolved, normalized)
}

struct ProjectAgentThreadPrincipal {
    kind: String,
    project_id: String,
    task_id: Option<String>,
}

fn library_add_task_for_thread(conn: &Connection, thread_id: &str) -> Option<(String, String)> {
    conn.query_row(
        "SELECT task_id, project_id FROM project_agent_tasks WHERE assigned_thread_id = ?1 \
         ORDER BY updated_at DESC LIMIT 1",
        [thread_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

fn resolve_project_agent_thread_principal(
    conn: &Connection,
    thread_id: &str,
) -> Result<ProjectAgentThreadPrincipal, WsErr> {
    if let Some(project_id) = conn
        .query_row(
            "SELECT project_id FROM project_agent_configs WHERE coordinator_thread_id = ?1",
            [thread_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| err(error.to_string()))?
    {
        require_hub_project(conn, &project_id)?;
        return Ok(ProjectAgentThreadPrincipal {
            kind: "coordinator".to_string(),
            project_id,
            task_id: None,
        });
    }

    let managed_worker = conn
        .query_row(
            "SELECT project_id, task_id FROM project_agent_managed_workers WHERE thread_id = ?1",
            [thread_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|error| err(error.to_string()))?;
    let task = library_add_task_for_thread(conn, thread_id);
    if let Some((project_id, _worker_task_id)) = managed_worker {
        require_hub_project(conn, &project_id)?;
        let task_id = task
            .as_ref()
            .filter(|(_, task_project)| task_project == &project_id)
            .map(|(task_id, _)| task_id.clone());
        return Ok(ProjectAgentThreadPrincipal {
            kind: "worker".to_string(),
            project_id,
            task_id,
        });
    }
    if let Some((task_id, project_id)) = task {
        require_hub_project(conn, &project_id)?;
        return Ok(ProjectAgentThreadPrincipal {
            kind: "worker".to_string(),
            project_id,
            task_id: Some(task_id),
        });
    }

    let shell = conn
        .query_row(
            "SELECT project_id, creation_source, source_thread_id FROM projection_threads \
             WHERE thread_id = ?1",
            [thread_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| err(error.to_string()))?;
    let Some((shell_project_id, creation_source, source_thread_id)) = shell else {
        return Err(err("Thread was not found."));
    };

    if creation_source.as_deref() == Some("synara_mcp") {
        if let Some(source_thread_id) = source_thread_id.as_deref() {
            if let Some(project_id) = conn
                .query_row(
                    "SELECT project_id FROM project_agent_configs WHERE coordinator_thread_id = ?1",
                    [source_thread_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| err(error.to_string()))?
            {
                require_hub_project(conn, &project_id)?;
                return Ok(ProjectAgentThreadPrincipal {
                    kind: "worker".to_string(),
                    project_id,
                    task_id: None,
                });
            }
        }
    }

    let host = conn
        .query_row(
            "SELECT kind, workspace_root FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
            [&shell_project_id],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(|error| err(error.to_string()))?;
    if host.as_ref().is_some_and(|(kind, root)| {
        is_group_coordinator_host(kind.as_deref(), root.as_deref())
    }) {
        let configured = conn
            .query_row(
                "SELECT 1 FROM project_agent_configs WHERE project_id = ?1",
                [&shell_project_id],
                |_| Ok(()),
            )
            .optional()
            .map_err(|error| err(error.to_string()))?
            .is_some();
        if configured {
            return Ok(ProjectAgentThreadPrincipal {
                kind: "group-member".to_string(),
                project_id: shell_project_id.clone(),
                task_id: None,
            });
        }
    }

    if let Some(project_id) = conn
        .query_row(
            "SELECT c.project_id FROM project_agent_configs c \
             JOIN project_agent_thread_index i ON i.project_id = c.project_id \
             WHERE i.thread_id = ?1 LIMIT 1",
            [thread_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| err(error.to_string()))?
    {
        return Ok(ProjectAgentThreadPrincipal {
            kind: "group-member".to_string(),
            project_id,
            task_id: None,
        });
    }

    Ok(ProjectAgentThreadPrincipal {
        kind: "unmanaged".to_string(),
        project_id: shell_project_id,
        task_id: None,
    })
}

/// Port of `ProjectAgentService.assertCallerMayDriveManagedThread`: workers
/// may not drive further managed threads, and a coordinator may drive a thread
/// outside its own project only when that project is linked and the target is
/// an owned managed worker or task-assigned worker thread.
pub(crate) fn assert_caller_may_drive_managed_thread(
    conn: &Connection,
    caller_thread_id: &str,
    target_thread_id: &str,
) -> Result<(), WsErr> {
    let caller = resolve_project_agent_thread_principal(conn, caller_thread_id)?;
    if caller.kind == "worker" {
        return Err(WsErr(
            "Workers cannot create further workers by default.".into(),
            Some("forbidden"),
        ));
    }

    let target_project: Option<String> = conn
        .query_row(
            "SELECT project_id FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
            [target_thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| err("Failed to load target thread."))?;
    let Some(target_project) = target_project else {
        return Err(WsErr(
            "Target thread was not found.".into(),
            Some("not-found"),
        ));
    };

    if caller.kind == "coordinator" && target_project != caller.project_id {
        let config_exists: bool = conn
            .query_row(
                "SELECT COUNT(1) FROM project_agent_configs WHERE project_id = ?1",
                [&caller.project_id],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        if !config_exists {
            return Err(WsErr(
                "Project Coordinator is not configured.".into(),
                Some("unconfigured"),
            ));
        }

        let linked: bool = conn
            .query_row(
                "SELECT COUNT(1) FROM project_agent_linked_projects \
                 WHERE project_id = ?1 AND linked_project_id = ?2",
                rusqlite::params![&caller.project_id, &target_project],
                |row| row.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .unwrap_or(false);
        if !linked {
            return Err(WsErr(
                "Cross-project control is blocked.".into(),
                Some("forbidden"),
            ));
        }

        let worker_project: Option<String> = conn
            .query_row(
                "SELECT project_id FROM project_agent_managed_workers WHERE thread_id = ?1",
                [target_thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| err("Failed to load worker ownership."))?;
        if let Some(worker_project) = worker_project {
            if worker_project == caller.project_id {
                return Ok(());
            }
            return Err(WsErr(
                "Cross-project control is blocked.".into(),
                Some("forbidden"),
            ));
        }

        let task_project: Option<String> = conn
            .query_row(
                "SELECT project_id FROM project_agent_tasks WHERE assigned_thread_id = ?1 \
                 ORDER BY updated_at DESC LIMIT 1",
                [target_thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| err("Failed to load worker task ownership."))?;
        if task_project.as_deref() == Some(caller.project_id.as_str()) {
            return Ok(());
        }
        return Err(WsErr(
            "Cross-project control is blocked.".into(),
            Some("forbidden"),
        ));
    }

    Ok(())
}

fn trimmed_tool_input(args: &Value, key: &str, max_chars: usize, required: bool) -> Result<Option<String>, WsErr> {
    let Some(value) = args.get(key) else {
        return if required {
            Err(err(format!("Missing required argument: {key}")))
        } else {
            Ok(None)
        };
    };
    let Some(raw) = value.as_str() else {
        return if required {
            Err(err(format!("Missing required argument: {key}")))
        } else {
            Ok(None)
        };
    };
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        return Err(err(format!("Invalid tool input: {key}")));
    }
    Ok(Some(trimmed))
}

fn resolve_library_add_workspace(
    conn: &Connection,
    thread_id: &str,
) -> Result<(PathBuf, String), WsErr> {
    let row = conn
        .query_row(
            "SELECT t.title, t.env_mode, t.worktree_path, t.working_directory, p.workspace_root \
             FROM projection_threads t \
             LEFT JOIN projection_projects p ON p.project_id = t.project_id \
             WHERE t.thread_id = ?1",
            [thread_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|error| err(error.to_string()))?;
    let Some((title, env_mode, worktree_path, working_directory, project_root)) = row else {
        return Err(err("Calling thread was not found."));
    };
    let worktree_path = worktree_path.filter(|value| !value.trim().is_empty());
    let worktree_mode = worktree_path.is_some() || env_mode.as_deref() == Some("worktree");
    let workspace = if worktree_mode {
        let working_inside_worktree = match (worktree_path.as_deref(), working_directory.as_deref()) {
            (Some(worktree), Some(working)) => {
                !working.replace('\\', "/").split('/').any(|segment| segment == "..")
                    && root_within(working, worktree)
            }
            _ => false,
        };
        if working_inside_worktree {
            working_directory.clone()
        } else {
            worktree_path.clone()
        }
    } else {
        working_directory.clone().or(project_root.clone())
    };
    let Some(workspace) = workspace.filter(|value| !value.trim().is_empty()) else {
        return Err(err("The calling thread has no workspace yet."));
    };
    Ok((PathBuf::from(workspace), title))
}

fn library_source_path_is_absolute(raw: &str, path: &Path) -> bool {
    path.is_absolute()
        || (cfg!(windows) && (raw.starts_with('/') || raw.starts_with('\\')))
}

fn resolve_library_add_source(
    conn: &Connection,
    thread_id: &str,
    source_path: &str,
) -> Result<(PathBuf, String), WsErr> {
    let (workspace_root, thread_title) = resolve_library_add_workspace(conn, thread_id)?;
    let raw = PathBuf::from(source_path);
    let candidate = if library_source_path_is_absolute(source_path, &raw) {
        raw
    } else {
        workspace_root.join(raw)
    };
    let real_root = realpath_normalized(&workspace_root).map_err(|_| {
        err(format!(
            "Library source \"{source_path}\" was not found in the workspace."
        ))
    })?;
    let real_target = realpath_normalized(&candidate).map_err(|_| {
        err(format!(
            "Library source \"{source_path}\" was not found in the workspace."
        ))
    })?;
    if !library_path_contains(&real_root, &real_target) {
        return Err(err(format!(
            "Library source \"{source_path}\" must stay inside the calling thread's workspace."
        )));
    }
    if same_library_path(&real_root, &real_target) {
        return Err(err(
            "Choose a file or folder inside the workspace, not the workspace root.",
        ));
    }
    if library_relative_components(&real_root, &real_target)
        .unwrap_or_default()
        .iter()
        .any(|segment| segment.to_string_lossy().eq_ignore_ascii_case(".git"))
    {
        return Err(err(format!(
            "Library source \"{source_path}\" cannot address repository metadata."
        )));
    }
    Ok((real_target, thread_title))
}

fn copy_library_add_tree(
    source: &Path,
    target: &Path,
    filter_name: bool,
    file_count: &mut usize,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(source).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        if filter_name {
            let name = source
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.eq_ignore_ascii_case(".git") || name == "node_modules" {
                return Ok(());
            }
        }
        std::fs::create_dir_all(target).map_err(|error| error.to_string())?;
        for entry in std::fs::read_dir(source).map_err(|error| error.to_string())? {
            let entry = entry.map_err(|error| error.to_string())?;
            copy_library_add_tree(
                &entry.path(),
                &target.join(entry.file_name()),
                true,
                file_count,
                total_bytes,
            )?;
        }
        return Ok(());
    }
    if !metadata.is_file() {
        return Ok(());
    }
    *file_count += 1;
    *total_bytes = total_bytes.saturating_add(metadata.len());
    if *file_count > 10_000 {
        return Err("A library add is limited to 10000 files.".to_string());
    }
    if *total_bytes > 256 * 1024 * 1024 {
        return Err("A library add is limited to 256 MB total.".to_string());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    std::fs::copy(source, target).map_err(|error| error.to_string())?;
    Ok(())
}

pub(crate) fn library_add_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let project_id = trimmed_tool_input(args, "projectId", usize::MAX, true)?
        .unwrap_or_default();
    let source_path = trimmed_tool_input(args, "sourcePath", 4_096, true)?
        .unwrap_or_default();
    let destination_path = trimmed_tool_input(args, "destinationPath", 4_096, false)?;
    let request_id = trimmed_tool_input(args, "requestId", 256, false)?
        .unwrap_or_else(crate::orchestration_engine::uuid_v4);
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to load project coordinator."))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|error| err(error.to_string()))?;
    let principal = resolve_project_agent_thread_principal(&conn, caller_thread)?;
    if principal.project_id != project_id {
        return Err(err(
            "This thread cannot access another project's coordinator.",
        ));
    }
    require_hub_project(&conn, &project_id)?;
    if let Some(receipt) = replay_receipt(&conn, &request_id, &project_id) {
        return Ok(receipt);
    }

    let _root_permit = acquire_library_root_lock(&project_id);
    let root = library_root(&conn, &project_id)?;
    let config = config_row(&conn, &project_id)?;
    let managed = config.as_ref().and_then(|row| cfg_get(row, 18)).is_none();
    let remote_url = config.as_ref().and_then(|row| cfg_get(row, 19));
    let push_on_change = config
        .as_ref()
        .and_then(|row| cfg_get(row, 20))
        .is_some_and(|value| value == "1");

    let (result, thread_title) = {
        let _queue_permit = acquire_library_queue_lock(&root);
        let (source, thread_title) = resolve_library_add_source(&conn, caller_thread, &source_path)?;
        ensure_library_repo(&root, managed, &project_id)
            .map_err(|_| err("Failed to prepare the hub library."))?;
        std::fs::symlink_metadata(&source).map_err(|_| {
            err(format!("Library source \"{source_path}\" was not found."))
        })?;
        let base_name = source
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "library-item".to_string());
        let requested_raw = destination_path.clone().unwrap_or_else(|| base_name.clone());
        let requested = normalize_library_path(&requested_raw)
            .map_err(|_| err("Failed to resolve the library destination."))?;
        let mut relative_path = requested.clone();
        let requested_target = library_candidate(&root, &requested);
        if std::fs::metadata(&requested_target)
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false)
        {
            relative_path = format!("{requested}/{base_name}");
        }
        let target = resolve_library_write_target(&root, &relative_path)
            .map_err(|_| err("Failed to resolve the library destination."))?;
        let mut file_count = 0usize;
        let mut total_bytes = 0u64;
        copy_library_add_tree(&source, &target, false, &mut file_count, &mut total_bytes)
            .map_err(|cause| {
                if cause.starts_with("A library add is limited") {
                    err(cause)
                } else {
                    err("Failed to copy into the hub library.")
                }
            })?;
        let commit = commit_library_change(
            &root,
            &format!("Add {relative_path} from {thread_title}"),
        )
        .map_err(|_| err("Failed to commit the hub library."))?;
        let commit_sha = commit
            .get("commitSha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        (
            json!({
                "path": relative_path,
                "commitSha": commit_sha,
            }),
            thread_title,
        )
    };

    push_library_in_background(&root, remote_url, push_on_change);
    let path = result
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source = (path.chars().count() <= 504).then(|| json!({ "path": format!("library/{path}") }));
    append_activity_with_source(
        &conn,
        &project_id,
        "document-written",
        if principal.kind == "coordinator" { "coordinator" } else { "worker" },
        Some(caller_thread),
        None,
        if principal.kind == "worker" {
            principal.task_id.as_deref()
        } else {
            None
        },
        source,
        &format!("Added {path} to the library from {thread_title}"),
        &crate::todo::iso_now_ms(),
    )?;
    store_receipt(&conn, &request_id, &project_id, "libraryAdd", &result);
    Ok(result)
}

fn ignored_library_entry_name(name: &str) -> bool {
    matches!(
        name,
        ".DS_Store" | "Thumbs.db" | ".gitkeep" | ".gitignore" | ".gitattributes" | ".synara-library"
    ) || name.eq_ignore_ascii_case(".git")
}

fn localeish_compare(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| right.cmp(left))
}

fn read_library_entries(root: &Path, normalized: &str) -> Result<Vec<Value>, WsErr> {
    let dir = resolve_library_dir(root, normalized)?;
    let read_dir = std::fs::read_dir(&dir)
        .map_err(|_| err("Failed to list the library directory."))?;
    let mut entries = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|_| err("Failed to list the library directory."))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if ignored_library_entry_name(&name) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(entry.path()).map_err(|_| {
            err(format!("Failed to inspect library entry \"{name}\"."))
        })?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let kind = if metadata.is_dir() {
            "directory"
        } else if metadata.is_file() {
            "file"
        } else {
            continue;
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| crate::todo::iso_from_ms(duration.as_millis() as i64))
            .unwrap_or_default();
        entries.push(json!({
            "name": name,
            "relativePath": if normalized.is_empty() {
                name.clone()
            } else {
                format!("{normalized}/{name}")
            },
            "kind": kind,
            "sizeBytes": if kind == "file" { metadata.len() } else { 0 },
            "modifiedAt": modified,
        }));
    }
    entries.sort_by(|left, right| {
        let left_directory = left["kind"].as_str() == Some("directory");
        let right_directory = right["kind"].as_str() == Some("directory");
        right_directory
            .cmp(&left_directory)
            .then_with(|| {
                localeish_compare(
                    left["name"].as_str().unwrap_or_default(),
                    right["name"].as_str().unwrap_or_default(),
                )
            })
    });
    Ok(entries)
}

fn library_list(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let _root_permit = acquire_library_root_lock(&project_id);
    let copy = open_state_copy().ok_or_else(|| err("Failed to list the hub library."))?;
    let conn = &copy.conn;
    require_hub_project(conn, &project_id)?;
    let root = library_root(conn, &project_id)?;
    let managed = config_row(conn, &project_id)?
        .and_then(|c| cfg_get(&c, 18))
        .is_none();
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)
        .map_err(|_| err("Failed to prepare the hub library."))?;
    let rel = payload["relativePath"].as_str().unwrap_or("");
    let normalized = if rel.is_empty() {
        String::new()
    } else {
        normalize_library_path(rel)?
    };
    let entries = read_library_entries(&root, &normalized)?;
    Ok(json!({"root": root.to_string_lossy(), "entries": entries}))
}

pub(crate) fn library_list_for_thread(args: &Value, caller_thread: &str) -> Result<Value, WsErr> {
    let project_id = trimmed_tool_input(args, "projectId", usize::MAX, true)?
        .unwrap_or_default();
    let relative_path = trimmed_tool_input(args, "relativePath", usize::MAX, false)?;
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to load project coordinator."))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|error| err(error.to_string()))?;
    let principal = resolve_project_agent_thread_principal(&conn, caller_thread)?;
    if principal.project_id != project_id {
        return Err(err(
            "This thread cannot access another project's coordinator.",
        ));
    }
    require_hub_project(&conn, &project_id)?;

    let _root_permit = acquire_library_root_lock(&project_id);
    let root = library_root(&conn, &project_id)
        .map_err(|_| err("Failed to resolve the hub library."))?;
    let managed = config_row(&conn, &project_id)
        .map_err(|_| err("Failed to resolve the hub library."))?
        .and_then(|row| cfg_get(&row, 18))
        .is_none();
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)
        .map_err(|_| err("Failed to prepare the hub library."))?;
    let normalized = match relative_path.as_deref() {
        None => String::new(),
        Some(path) => normalize_library_path(path)
            .map_err(|_| err("Failed to list the hub library."))?,
    };
    let entries = read_library_entries(&root, &normalized)
        .map_err(|_| err("Failed to list the hub library."))?;
    Ok(json!({"root": root.to_string_lossy(), "entries": entries}))
}

// Shared front-half for the mutating library ops: hub guard + root + ensure.
fn library_write_root(
    payload: &Value,
) -> Result<(PathBuf, String, bool, Option<String>, bool), WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let copy = open_state_copy().ok_or_else(|| err("Failed to prepare the hub library."))?;
    let conn = &copy.conn;
    require_hub_project(conn, &project_id)?;
    let root = library_root(conn, &project_id)?;
    let config = config_row(conn, &project_id).unwrap_or(None);
    let managed = config.as_ref().and_then(|c| cfg_get(c, 18)).is_none();
    let remote_url = config.as_ref().and_then(|c| cfg_get(c, 19));
    let push_on_change = config
        .as_ref()
        .and_then(|c| cfg_get(c, 20))
        .is_some_and(|value| value == "1");
    Ok((root, project_id, managed, remote_url, push_on_change))
}

fn library_mkdir(payload: &Value) -> Result<Value, WsErr> {
    let _root_permit = acquire_library_root_lock(payload["projectId"].as_str().unwrap_or_default());
    let (root, project_id, managed, remote_url, push_on_change) = library_write_root(payload)?;
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)?;
    let rel = payload["relativePath"].as_str().unwrap_or_default();
    let normalized = normalize_library_path(rel)?;
    let target = resolve_library_create_target(&root, &normalized)?;
    std::fs::create_dir_all(&target).map_err(|_| {
        err(format!(
            "Could not create library directory \"{normalized}\"."
        ))
    })?;
    if std::fs::read_dir(&target)
        .map(|mut r| r.next().is_none())
        .unwrap_or(true)
    {
        let _ = std::fs::write(target.join(".gitkeep"), "");
    }
    let result = commit_library_change(&root, &format!("Create {normalized}"))?;
    push_library_in_background(&root, remote_url, push_on_change);
    Ok(result)
}

fn library_rename(payload: &Value) -> Result<Value, WsErr> {
    let _root_permit = acquire_library_root_lock(payload["projectId"].as_str().unwrap_or_default());
    let (root, project_id, managed, remote_url, push_on_change) = library_write_root(payload)?;
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)?;
    let from = payload["from"].as_str().unwrap_or_default();
    let to = payload["to"].as_str().unwrap_or_default();
    let from_n = normalize_library_path(from)?;
    let to_n = normalize_library_path(to)?;
    let source = resolve_library_target(&root, &from_n)?;
    let destination = resolve_library_create_target(&root, &to_n)?;
    if destination.exists() {
        return Err(err(format!(
            "A library entry already exists at \"{to_n}\"."
        )));
    }
    std::fs::rename(&source, &destination)
        .map_err(|_| err(format!("Could not rename \"{from_n}\" to \"{to_n}\".")))?;
    let result = commit_library_change(&root, &format!("Rename {from_n} to {to_n}"))?;
    push_library_in_background(&root, remote_url, push_on_change);
    Ok(result)
}

fn library_delete(payload: &Value) -> Result<Value, WsErr> {
    let _root_permit = acquire_library_root_lock(payload["projectId"].as_str().unwrap_or_default());
    let (root, project_id, managed, remote_url, push_on_change) = library_write_root(payload)?;
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)?;
    let rel = payload["relativePath"].as_str().unwrap_or_default();
    let normalized = normalize_library_path(rel)?;
    let (parent_relative, leaf) = match normalized.rfind('/') {
        Some(index) => (&normalized[..index], &normalized[index + 1..]),
        None => ("", normalized.as_str()),
    };
    let parent_dir = resolve_library_dir(&root, parent_relative)?;
    let target = parent_dir.join(leaf);
    let meta = std::fs::symlink_metadata(&target)
        .map_err(|_| err(format!("Library path \"{normalized}\" was not found.")))?;
    let removal = if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(&target)
    } else if meta.file_type().is_symlink() && cfg!(windows) {
        if std::fs::metadata(&target)
            .map(|target_meta| target_meta.is_dir())
            .unwrap_or(false)
        {
            std::fs::remove_dir(&target)
        } else {
            std::fs::remove_file(&target).or_else(|_| std::fs::remove_dir(&target))
        }
    } else {
        std::fs::remove_file(&target)
    };
    removal.map_err(|_| err(format!("Could not delete library entry \"{normalized}\".")))?;
    let result = commit_library_change(&root, &format!("Delete {normalized}"))?;
    push_library_in_background(&root, remote_url, push_on_change);
    Ok(result)
}

fn library_history(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let _root_permit = acquire_library_root_lock(&project_id);
    let copy = open_state_copy().ok_or_else(|| err("Failed to load library history."))?;
    let conn = &copy.conn;
    require_hub_project(conn, &project_id)?;
    let root = library_root(conn, &project_id)?;
    let managed = config_row(conn, &project_id)
        .unwrap_or(None)
        .and_then(|c| cfg_get(&c, 18))
        .is_none();
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)?;
    let rel = payload["relativePath"].as_str();
    let normalized = match rel {
        Some(r) if !r.is_empty() => Some(normalize_library_path(r)?),
        _ => None,
    };
    let fmt = "--format=%H\x1f%an\x1f%aI\x1f%s";
    let out = match &normalized {
        Some(n) => run_git(&root, &["log", fmt, "--follow", "--", n])?,
        None => run_git(&root, &["log", fmt])?,
    };
    let mut commits = Vec::new();
    for line in out.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(4, '\x1f');
        let (Some(sha), Some(author), Some(at)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let message = parts.next().unwrap_or("(no message)");
        commits.push(json!({
            "sha": sha,
            "author": author,
            "at": at,
            "message": if message.is_empty() { "(no message)" } else { message },
        }));
    }
    Ok(json!({"root": root.to_string_lossy(), "commits": commits}))
}

fn library_restore(payload: &Value) -> Result<Value, WsErr> {
    let _root_permit = acquire_library_root_lock(payload["projectId"].as_str().unwrap_or_default());
    let (root, project_id, managed, remote_url, push_on_change) = library_write_root(payload)?;
    let _queue_permit = acquire_library_queue_lock(&root);
    ensure_library_repo(&root, managed, &project_id)?;
    let rel = payload["relativePath"].as_str().unwrap_or_default();
    let normalized = normalize_library_path(rel)?;
    let sha = payload["sha"].as_str().unwrap_or_default();
    let valid = sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    if !valid {
        return Err(err(format!(
            "Commit \"{sha}\" is not a valid 40-character library commit sha."
        )));
    }
    if run_git(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{sha}^{{commit}}"),
        ],
    )
    .is_err()
    {
        return Err(err(format!(
            "Commit \"{sha}\" does not exist in this library's history."
        )));
    }
    // Resolve the name the entry had at `sha` (walk --follow renames backward).
    let path_exists_at = |name: &str| -> bool {
        run_git(&root, &["ls-tree", "-z", "--name-only", sha, "--", name])
            .map(|o| o.split('\0').any(|t| t == name))
            .unwrap_or(false)
    };
    let mut path_at_sha: Option<String> = None;
    if path_exists_at(&normalized) {
        path_at_sha = Some(normalized.clone());
    } else {
        let log = run_git(
            &root,
            &[
                "log",
                "--format=%H",
                "--follow",
                "-M",
                "--name-status",
                "-z",
                "--",
                &normalized,
            ],
        )
        .unwrap_or_default();
        let tokens: Vec<&str> = log.split('\0').filter(|t| !t.is_empty()).collect();
        let mut current = normalized.clone();
        let mut i = 0;
        while i < tokens.len() {
            let token = tokens[i];
            let is_sha = token.len() == 40 && token.bytes().all(|b| b.is_ascii_hexdigit());
            if is_sha {
                if run_git(&root, &["merge-base", "--is-ancestor", token, sha]).is_ok()
                    && path_exists_at(&current)
                {
                    path_at_sha = Some(current.clone());
                }
                break;
            }
            let stripped = token.strip_prefix('\n').unwrap_or(token);
            if stripped.starts_with('R')
                && stripped[1..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || stripped.len() == 1)
            {
                let (f, t) = (tokens.get(i + 1), tokens.get(i + 2));
                if let (Some(f), Some(t)) = (f, t) {
                    if *t == current {
                        current = f.to_string();
                    }
                }
                i += 3;
                continue;
            }
            i += 1;
        }
    }
    let Some(path_at_sha) = path_at_sha else {
        return Err(err(format!(
            "Commit \"{sha}\" did not change \"{normalized}\"."
        )));
    };
    run_git(&root, &["checkout", sha, "--", &path_at_sha])?;
    if path_at_sha != normalized {
        run_git(&root, &["mv", "-f", "--", &path_at_sha, &normalized])?;
    }
    let result = commit_library_change(&root, &format!("Restore {normalized} from {}", &sha[..7]))?;
    push_library_in_background(&root, remote_url, push_on_change);
    Ok(result)
}

fn library_status(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let _root_permit = acquire_library_root_lock(&project_id);
    let copy = open_state_copy().ok_or_else(|| err("Failed to load library status."))?;
    let conn = &copy.conn;
    require_hub_project(conn, &project_id)?;
    let root = library_root(conn, &project_id)?;
    let cfg = config_row(conn, &project_id).unwrap_or(None);
    let remote = cfg.as_ref().and_then(|c| cfg_get(c, 19));
    let record = std::fs::read_to_string(root.join(".git").join("synara-push-status.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    Ok(json!({
        "root": root.to_string_lossy(),
        "remoteConfigured": remote.is_some(),
        "lastPushAt": record.as_ref().and_then(|r| r["at"].as_str()),
        "lastPushError": record.as_ref().and_then(|r| r["error"].as_str()),
    }))
}

/// `{type:"snapshot", overview}` for `projectAgent.subscribe`; re-emitted by the
/// caller whenever the overview payload changes.
pub fn snapshot_event(project_id: &str) -> Result<Value, WsErr> {
    let copy = open_state_copy().ok_or_else(|| err("Failed to load project overview."))?;
    let overview = overview_for(&copy.conn, project_id)?;
    Ok(json!({ "type": "snapshot", "overview": overview }))
}

fn welcome_message_id(thread_id: &str) -> String {
    // sha1 v5-style: hash `${threadId}:welcome`, set variant+version bits
    let mut h = sha1::Sha1::new();
    sha1::Digest::update(&mut h, format!("{thread_id}:welcome").as_bytes());
    let mut bytes: [u8; 20] = sha1::Digest::finalize(h).into();
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn load_digest_row(
    conn: &Connection,
    project_id: &str,
) -> Option<(
    String,
    String,
    i64,
    i64,
    String,
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
)> {
    conn.query_row(
        "SELECT summary, focus_items_json, coverage_from_sequence, coverage_to_sequence, \
         historical_coverage, summarized_thread_count, pending_thread_count, generation_state, \
         generated_at, last_good_at, last_error FROM project_agent_digests WHERE project_id = ?1",
        [project_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        },
    )
    .optional()
    .ok()
    .flatten()
}

fn save_digest_row(
    conn: &Connection,
    project_id: &str,
    summary: &str,
    focus_items: &Value,
    coverage_from: i64,
    coverage_to: i64,
    historical: &str,
    summarized: i64,
    pending: i64,
    state: &str,
    generated_at: Option<&str>,
    last_good_at: Option<&str>,
    last_error: Option<&str>,
) -> Result<(), WsErr> {
    conn.execute(
        "INSERT OR REPLACE INTO project_agent_digests \
         (project_id, summary, focus_items_json, coverage_from_sequence, coverage_to_sequence, \
          historical_coverage, summarized_thread_count, pending_thread_count, generation_state, \
          generated_at, last_good_at, last_error) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        rusqlite::params![
            project_id,
            summary,
            focus_items.to_string(),
            coverage_from,
            coverage_to,
            historical,
            summarized,
            pending,
            state,
            generated_at,
            last_good_at,
            last_error,
        ],
    )
    .map_err(|e| err(e.to_string()))?;
    Ok(())
}

fn refresh_project_thread_index(
    conn: &Connection,
    project_id: &str,
    now: &str,
) -> Result<(i64, i64), WsErr> {
    #[derive(Clone)]
    struct Existing {
        excluded: bool,
        archived: bool,
        status: String,
        updated_at: Option<String>,
        summarized_at: Option<String>,
    }
    let mut existing = std::collections::HashMap::<String, Existing>::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at \
         FROM project_agent_thread_index WHERE project_id = ?1",
    ) {
        if let Ok(rows) = stmt.query_map([project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)? != 0,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        }) {
            for row in rows.flatten() {
                existing.insert(
                    row.0.clone(),
                    Existing {
                        excluded: row.1,
                        archived: row.2,
                        status: row.3,
                        updated_at: row.4,
                        summarized_at: row.5,
                    },
                );
            }
        }
    }
    let mut threads = Vec::<(String, bool, String)>::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id, archived_at, updated_at FROM projection_threads \
         WHERE project_id = ?1 AND deleted_at IS NULL ORDER BY updated_at DESC",
    ) {
        if let Ok(rows) = stmt.query_map([project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.is_some(),
                r.get::<_, String>(2)?,
            ))
        }) {
            threads = rows.flatten().collect();
        }
    }
    let mut assigned_coverage = existing
        .values()
        .filter(|entry| entry.status == "covered" && !entry.excluded)
        .count() as i64;
    for (thread_id, archived, thread_updated_at) in threads {
        let prior = existing.get(&thread_id);
        let excluded = prior.map(|entry| entry.excluded).unwrap_or(false);
        let already_covered = prior
            .map(|entry| entry.status == "covered" && !entry.excluded)
            .unwrap_or(false);
        let covered = already_covered || (!excluded && assigned_coverage < 20);
        if covered && !already_covered && !excluded {
            assigned_coverage += 1;
        }
        let status = if excluded {
            "skipped"
        } else if covered {
            "covered"
        } else {
            "pending"
        };
        let summarized_at = if covered {
            prior
                .and_then(|entry| entry.summarized_at.clone())
                .or_else(|| Some(now.to_string()))
        } else {
            prior.and_then(|entry| entry.summarized_at.clone())
        };
        let unchanged = prior.is_some_and(|entry| {
            entry.excluded == excluded
                && entry.archived == archived
                && entry.status == status
                && entry.updated_at.as_deref() == Some(thread_updated_at.as_str())
                && entry.summarized_at == summarized_at
        });
        if unchanged {
            continue;
        }
        conn.execute(
            "INSERT OR REPLACE INTO project_agent_thread_index \
             (project_id, thread_id, excluded, archived, summary_status, last_updated_at, last_summarized_at) \
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            rusqlite::params![
                project_id, thread_id, if excluded { 1 } else { 0 }, if archived { 1 } else { 0 },
                status, thread_updated_at, summarized_at,
            ],
        ).map_err(|e| err(e.to_string()))?;
    }
    let summarized: i64 = conn.query_row(
        "SELECT COUNT(1) FROM project_agent_thread_index WHERE project_id = ?1 AND summary_status = 'covered'",
        [project_id], |r| r.get(0),
    ).map_err(|e| err(e.to_string()))?;
    let pending: i64 = conn.query_row(
        "SELECT COUNT(1) FROM project_agent_thread_index WHERE project_id = ?1 AND excluded = 0 AND summary_status = 'pending'",
        [project_id], |r| r.get(0),
    ).map_err(|e| err(e.to_string()))?;
    Ok((summarized, pending))
}

fn generate_digest_now(conn: &Connection, project_id: &str) -> Result<(), WsErr> {
    if config_row(conn, project_id)?.is_none() {
        return Err(err("Project coordinator not found."));
    }
    let now = crate::todo::iso_now_ms();
    let previous = load_digest_row(conn, project_id);
    let (summarized, pending) = refresh_project_thread_index(conn, project_id, &now)?;

    let mut activity = Vec::<(String, i64, String)>::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT activity_id, sequence, summary FROM project_agent_activity \
         WHERE project_id = ?1 AND kind != 'wake-skipped' ORDER BY sequence DESC LIMIT 40",
    ) {
        if let Ok(rows) = stmt.query_map([project_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            activity = rows.flatten().collect();
        }
    }
    let coverage_to = activity
        .first()
        .map(|(_, sequence, _)| *sequence)
        .or(previous.as_ref().map(|row| row.3))
        .unwrap_or(0);
    let coverage_from = previous.as_ref().map(|row| row.2).unwrap_or(0);
    let previous_summary = previous
        .as_ref()
        .and_then(|row| sanitize_digest_summary(Some(row.0.clone())));
    let previous_focus = previous
        .as_ref()
        .and_then(|row| serde_json::from_str::<Value>(&row.1).ok())
        .unwrap_or_else(|| json!([]));
    let running_summary = previous_summary
        .clone()
        .unwrap_or_else(|| "Generating project summary…".into());
    save_digest_row(
        conn,
        project_id,
        &running_summary,
        &previous_focus,
        coverage_from,
        coverage_to,
        if pending > 0 { "partial" } else { "complete" },
        summarized,
        pending,
        "running",
        previous.as_ref().and_then(|row| row.8.as_deref()),
        previous.as_ref().and_then(|row| row.9.as_deref()),
        None,
    )?;

    let activity_text = activity
        .iter()
        .map(|(id, _, summary)| format!("{id}: {summary}"))
        .collect::<Vec<_>>()
        .join("\n");
    let pinned_titles = previous_focus
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("pinned").and_then(Value::as_bool) == Some(true))
                .filter_map(|item| item.get("title").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let prompt = [
        "You are writing a project digest for Synara's Project panel.",
        "Return a JSON object with keys: summary, focusItems.",
        "Respond with only the JSON object, no prose and no code fences.",
        "Rules:",
        "- summary is at most 600 characters",
        "- every focus item must include a source reference from the activity",
        "- do not invent completed work or accepted tasks",
        "- preserve pinned focus items",
        "- if sources are missing, return fewer focus items rather than unsourced ones",
        "- do not mention goals or tell the user to start a goal; goals are optional",
        "- summarize current work and workers, not setup status",
        "",
        "Previous summary:",
        previous_summary.as_deref().unwrap_or("(none)"),
        "",
        "Coverage:",
        &format!("summarized={summarized} pending={pending}"),
        "",
        "Pinned focus:",
        if pinned_titles.is_empty() {
            "(none)"
        } else {
            &pinned_titles
        },
        "",
        "Activity:",
        if activity_text.is_empty() {
            "(none)"
        } else {
            &activity_text
        },
    ]
    .join("\n");
    let schema = json!({
        "type": "object",
        "properties": {
            "summary": {"type": "string"},
            "focusItems": {"type": "array", "items": {"type": "object", "properties": {
                "title": {"type": "string"}, "kind": {"enum": ["task", "message", "artifact", "blocker"]}, "source": {"type": "string"}
            }, "required": ["title", "kind", "source"]}}
        },
        "required": ["summary", "focusItems"],
    });
    let settings = crate::server_settings::current();
    let model = settings
        .pointer("/textGenerationModelSelection/model")
        .and_then(Value::as_str);
    let generated = crate::textgen::claude_json_generate(&prompt, &schema, model);
    let now2 = crate::todo::iso_now_ms();
    match generated {
        Ok(value) => {
            let summary = sanitize_digest_summary(
                value
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            )
            .unwrap_or_else(|| "Coordinator is ready.".into());
            let mut allowed: std::collections::HashSet<String> =
                activity.iter().map(|(id, _, _)| id.clone()).collect();
            if let Ok(mut stmt) = conn
                .prepare("SELECT task_id FROM project_agent_tasks WHERE project_id = ?1 LIMIT 100")
            {
                if let Ok(rows) = stmt.query_map([project_id], |r| r.get::<_, String>(0)) {
                    allowed.extend(rows.flatten());
                }
            }
            if let Ok(mut stmt) = conn
                .prepare("SELECT thread_id FROM project_agent_thread_index WHERE project_id = ?1")
            {
                if let Ok(rows) = stmt.query_map([project_id], |r| r.get::<_, String>(0)) {
                    allowed.extend(rows.flatten());
                }
            }
            if let Ok(mut stmt) = conn.prepare(
                "SELECT logical_path FROM project_agent_document_heads WHERE project_id = ?1",
            ) {
                if let Ok(rows) = stmt.query_map([project_id], |r| r.get::<_, String>(0)) {
                    allowed.extend(rows.flatten());
                }
            }
            let mut generated_focus = Vec::new();
            if let Some(items) = value.get("focusItems").and_then(Value::as_array) {
                for (index, item) in items.iter().enumerate() {
                    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                    let source = item.get("source").and_then(Value::as_str).unwrap_or("");
                    let title = item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if title.is_empty()
                        || !matches!(kind, "task" | "message" | "artifact" | "blocker")
                        || !allowed.contains(source)
                    {
                        continue;
                    }
                    let mut focus = json!({"id": format!("focus-{index}-{source}"), "title": title, "kind": kind, "pinned": false});
                    match kind {
                        "task" => focus["taskId"] = json!(source),
                        "message" => focus["sourceThreadId"] = json!(source),
                        "artifact" => focus["artifactPath"] = json!(source),
                        _ => {}
                    }
                    generated_focus.push(focus);
                }
            }
            let mut merged = Vec::new();
            let mut seen = std::collections::HashSet::new();
            if let Some(items) = previous_focus.as_array() {
                for item in items
                    .iter()
                    .filter(|item| item.get("pinned").and_then(Value::as_bool) == Some(true))
                {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        seen.insert(id.to_string());
                    }
                    let mut pinned = item.clone();
                    pinned["pinned"] = json!(true);
                    merged.push(pinned);
                }
            }
            for item in generated_focus {
                if seen.insert(item["id"].as_str().unwrap_or_default().to_string()) {
                    merged.push(item);
                }
            }
            save_digest_row(
                conn,
                project_id,
                &summary,
                &json!(merged),
                coverage_from,
                coverage_to,
                if pending > 0 { "partial" } else { "complete" },
                summarized,
                pending,
                "idle",
                Some(&now2),
                Some(&now2),
                None,
            )?;
        }
        Err(error) => {
            let message = strip_ansi(&error.0)
                .trim()
                .chars()
                .take(2000)
                .collect::<String>();
            let summary = previous_summary.unwrap_or_else(|| {
                "Project summary is unavailable until the next successful refresh.".into()
            });
            save_digest_row(
                conn,
                project_id,
                &summary,
                &previous_focus,
                coverage_from,
                coverage_to,
                if pending > 0 { "partial" } else { "complete" },
                summarized,
                pending,
                "failed",
                previous.as_ref().and_then(|row| row.8.as_deref()),
                previous.as_ref().and_then(|row| row.9.as_deref()),
                Some(&message),
            )?;
        }
    }
    Ok(())
}

fn refresh_digest(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    if project_id.is_empty() {
        return Err(err("projectId is required"));
    }
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to refresh the project digest."))?;
    generate_digest_now(&conn, project_id)?;
    get_overview(&json!({"projectId": project_id}))
}

fn backfill_summaries(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    if project_id.is_empty() {
        return Err(err("projectId is required"));
    }
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to backfill thread summaries."))?;
    if config_row(&conn, project_id)?.is_none() {
        return Err(err("Project coordinator not found."));
    }
    let now = crate::todo::iso_now_ms();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT thread_id FROM project_agent_thread_index WHERE project_id = ?1 AND excluded = 0 AND summary_status = 'pending' ORDER BY last_updated_at ASC LIMIT 20"
    ) {
        let ids: Vec<String> = stmt.query_map([project_id], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect()).unwrap_or_default();
        for thread_id in ids {
            conn.execute(
                "UPDATE project_agent_thread_index SET summary_status = 'covered', last_summarized_at = ?3 WHERE project_id = ?1 AND thread_id = ?2",
                rusqlite::params![project_id, thread_id, now],
            ).map_err(|e| err(e.to_string()))?;
        }
    }
    generate_digest_now(&conn, project_id)?;
    get_overview(&json!({"projectId": project_id}))
}

fn resolve_worker(payload: &Value) -> Result<Value, WsErr> {
    let project_id = payload["projectId"].as_str().unwrap_or_default();
    let thread_id = payload["threadId"].as_str().unwrap_or_default();
    let action = payload["action"].as_str().unwrap_or_default();
    let request_id = payload["requestId"].as_str().unwrap_or_default();
    if project_id.is_empty() || thread_id.is_empty() || !matches!(action, "stop" | "retry") {
        return Err(err("Invalid worker resolution request."));
    }
    let conn = crate::orchestration_engine::open_state_rw()
        .map_err(|_| err("Failed to resolve the worker alert."))?;
    if config_row(&conn, project_id)?.is_none() {
        return Err(err("Project coordinator not found."));
    }
    let worker: Option<(String, Option<String>, String)> = conn.query_row(
        "SELECT project_id, task_prompt, updated_at FROM project_agent_managed_workers WHERE thread_id = ?1",
        [thread_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional().map_err(|e| err(e.to_string()))?;
    let Some((worker_project, task_prompt, expected_updated)) = worker else {
        return Err(err("Managed worker not found."));
    };
    if worker_project != project_id {
        return Err(err("Managed worker not found."));
    }
    let now = crate::todo::iso_now_ms();
    let persist = |conn: &Connection,
                   extra_sql: &str,
                   extra_params: Vec<String>|
     -> Result<(), WsErr> {
        let sql = format!(
            "UPDATE project_agent_managed_workers SET needs_you = 0, needs_you_at = NULL, updated_at = ?2{extra_sql} \
             WHERE thread_id = ?1 AND updated_at = ?3"
        );
        let mut params: Vec<rusqlite::types::Value> = vec![
            thread_id.to_string().into(),
            now.clone().into(),
            expected_updated.clone().into(),
        ];
        params.extend(extra_params.clone().into_iter().map(Into::into));
        let changed = conn
            .execute(&sql, params_from_iter(params))
            .map_err(|e| err(e.to_string()))?;
        if changed == 0 {
            conn.execute(
                &format!("UPDATE project_agent_managed_workers SET needs_you = 0, needs_you_at = NULL{extra_sql} WHERE thread_id = ?1"),
                {
                    let mut params: Vec<rusqlite::types::Value> = vec![thread_id.to_string().into()];
                    params.extend(extra_params.into_iter().map(Into::into));
                    params_from_iter(params)
                },
            ).map_err(|e| err(e.to_string()))?;
        }
        Ok(())
    };
    if action == "stop" {
        let command_id = format!("agent-resolve:{request_id}:stop");
        let result = crate::orchestration_engine::handle(
            "orchestration.dispatchCommand",
            &json!({"type":"thread.turn.interrupt","commandId":command_id,"threadId":thread_id,"createdAt":now}),
        );
        if result.is_err() {
            return Err(err("Failed to interrupt the worker thread."));
        }
        persist(&conn, "", Vec::new())?;
        return Ok(json!({"resolved": true}));
    }
    let prompt = task_prompt
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .ok_or_else(|| err("This worker has no recorded task prompt to retry."))?;
    let shell: Option<(String, String)> = conn.query_row(
        "SELECT runtime_mode, interaction_mode FROM projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
        [thread_id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().map_err(|e| err(e.to_string()))?;
    let Some((runtime_mode, interaction_mode)) = shell else {
        return Err(err("Worker thread was not found."));
    };
    let command_id = format!("agent-resolve:{request_id}:retry");
    let message_id = format!("{command_id}:message");
    let result = crate::orchestration_engine::handle(
        "orchestration.dispatchCommand",
        &json!({
            "type":"thread.turn.start","commandId":command_id,"threadId":thread_id,
            "message":{"messageId":message_id,"role":"user","text":prompt,"attachments":[]},
            "dispatchMode":"queue","dispatchOrigin":"user","runtimeMode":runtime_mode,
            "interactionMode":interaction_mode,"createdAt":now,
        }),
    );
    if result.is_err() {
        return Err(err("Failed to re-dispatch the worker turn."));
    }
    persist(
        &conn,
        ", active_turn_origin = 'user', active_turn_command_id = ?4, settled_at = NULL, settle_outcome = NULL",
        vec![command_id],
    )?;
    Ok(json!({"resolved": true}))
}

pub fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "projectAgent.listTasks"
            | "projectAgent.listActivity"
            | "projectAgent.listDocuments"
            | "projectAgent.readDocument"
            | "projectAgent.listThreadIndex"
            | "projectAgent.listEvidence"
            | "projectAgent.listSummaries"
            | "projectAgent.getOverview"
            | "projectAgent.createTask"
            | "projectAgent.updateTask"
            | "projectAgent.startGoal"
            | "projectAgent.updateGoal"
            | "projectAgent.pauseGoal"
            | "projectAgent.resumeGoal"
            | "projectAgent.stopGoal"
            | "projectAgent.excludeThread"
            | "projectAgent.configure"
            | "projectAgent.linkProject"
            | "projectAgent.unlinkProject"
            | "projectAgent.writeDocument"
            | "projectAgent.pause"
            | "projectAgent.resume"
            | "projectAgent.archive"
            | "projectAgent.unarchive"
            | "projectAgent.pauseGroup"
            | "projectAgent.resumeGroup"
            | "projectAgent.archiveGroup"
            | "projectAgent.unarchiveGroup"
            | "projectAgent.deleteGroup"
            | "projectAgent.exportDocuments"
            | "projectAgent.restartCoordinator"
            | "projectAgent.delete"
            | "projectAgent.library.list"
            | "projectAgent.library.mkdir"
            | "projectAgent.library.rename"
            | "projectAgent.library.delete"
            | "projectAgent.library.history"
            | "projectAgent.library.restore"
            | "projectAgent.library.status"
            | "projectAgent.refreshDigest"
            | "projectAgent.backfillSummaries"
            | "projectAgent.resolveWorker"
    )
}

pub fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "projectAgent.listTasks" => list_tasks(payload),
        "projectAgent.listActivity" => list_activity(payload),
        "projectAgent.listDocuments" => list_documents(payload),
        "projectAgent.readDocument" => read_document(payload),
        "projectAgent.listThreadIndex" => list_thread_index(payload),
        "projectAgent.listEvidence" => list_evidence(payload),
        "projectAgent.listSummaries" => list_summaries(payload),
        "projectAgent.getOverview" => get_overview(payload),
        "projectAgent.createTask" => create_task(payload),
        "projectAgent.updateTask" => update_task(payload),
        "projectAgent.startGoal" => start_goal(payload),
        "projectAgent.updateGoal" => update_goal(payload),
        "projectAgent.pauseGoal" => update_goal_status(
            payload,
            "paused",
            "goal-paused",
            "Paused the project goal. Current tasks may settle.",
        ),
        "projectAgent.resumeGoal" => update_goal_status(
            payload,
            "active",
            "goal-resumed",
            "Resumed the project goal.",
        ),
        "projectAgent.stopGoal" => update_goal_status(
            payload,
            "stopped",
            "goal-stopped",
            "Stopped the project goal. Pending continuations were cancelled.",
        ),
        "projectAgent.excludeThread" => exclude_thread(payload),
        "projectAgent.configure" => configure(payload),
        "projectAgent.linkProject" => link_project(payload, false),
        "projectAgent.unlinkProject" => link_project(payload, true),
        "projectAgent.writeDocument" => write_document(payload),
        "projectAgent.pause" | "projectAgent.pauseGroup" => {
            lifecycle_group(payload, "pause", "Paused hub.", "Failed to pause the hub.")
        }
        "projectAgent.resume" | "projectAgent.resumeGroup" => lifecycle_group(
            payload,
            "resume",
            "Resumed hub.",
            "Failed to resume the hub.",
        ),
        "projectAgent.archive" | "projectAgent.archiveGroup" => lifecycle_group(
            payload,
            "archive",
            "Archived hub.",
            "Failed to archive the hub.",
        ),
        "projectAgent.unarchive" | "projectAgent.unarchiveGroup" => lifecycle_group(
            payload,
            "unarchive",
            "Unarchived hub.",
            "Failed to unarchive the hub.",
        ),
        "projectAgent.deleteGroup" => delete_group(payload),
        "projectAgent.exportDocuments" => export_documents(payload),
        "projectAgent.restartCoordinator" => restart_coordinator(payload),
        "projectAgent.delete" => delete_group(payload),
        "projectAgent.library.list" => library_list(payload),
        "projectAgent.library.mkdir" => library_mkdir(payload),
        "projectAgent.library.rename" => library_rename(payload),
        "projectAgent.library.delete" => library_delete(payload),
        "projectAgent.library.history" => library_history(payload),
        "projectAgent.library.restore" => library_restore(payload),
        "projectAgent.library.status" => library_status(payload),
        "projectAgent.refreshDigest" => refresh_digest(payload),
        "projectAgent.backfillSummaries" => backfill_summaries(payload),
        "projectAgent.resolveWorker" => resolve_worker(payload),
        _ => Err(err("Unknown projectAgent method")),
    }
}

#[cfg(test)]
mod seed_document_tests {
    use super::*;

    #[test]
    fn seed_documents_match_upstream_set() {
        assert_eq!(SEED_DOCUMENTS.len(), 9);
        let mut paths: Vec<&str> = SEED_DOCUMENTS.iter().map(|(path, _)| *path).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            vec![
                "archived.md",
                "artifacts/index.md",
                "decisions.md",
                "docs/project-bot.md",
                "instructions.md",
                "internal/manifest.json",
                "memory/MEMORY.md",
                "notes.md",
                "overview.md",
            ]
        );
        assert_eq!(
            seed_document_content("internal/manifest.json"),
            Some("{}\n")
        );
        assert_eq!(
            seed_document_content("memory/MEMORY.md"),
            Some(MEMORY_SEED_CONTENT)
        );
        assert!(PROJECT_BOT_PLAYBOOK.starts_with("# Hub coordinator playbook\n"));
        assert!(PROJECT_BOT_PLAYBOOK.ends_with("thread result you reviewed.\n"));
    }

    #[test]
    fn provider_health_unavailable_message_matches_upstream_semantics() {
        assert_eq!(upstream_provider_unavailable_message(None, "Codex"), None);
        assert_eq!(
            upstream_provider_unavailable_message(Some(&serde_json::json!({"available":true})), "Codex"),
            None
        );
        assert_eq!(
            upstream_provider_unavailable_message(Some(&serde_json::json!({"available":false})), "Codex"),
            Some("Codex is not installed or not on PATH.".to_string())
        );
        assert_eq!(
            upstream_provider_unavailable_message(
                Some(&serde_json::json!({"available":false,"message":"Codex CLI (`codex`) is not installed or not on PATH."})),
                "Codex"
            ),
            Some("Codex CLI (`codex`) is not installed or not on PATH.".to_string())
        );
        assert_eq!(
            upstream_provider_unavailable_message(Some(&serde_json::json!({})), "Codex"),
            Some("Codex is not installed or not on PATH.".to_string())
        );
    }

    #[test]
    fn heartbeat_prompt_contains_worker_recovery_rules() {
        assert!(PROJECT_BOT_HEARTBEAT_PROMPT.contains(
            "Synara's health monitor owns bounded retries."
        ));
        assert!(PROJECT_BOT_HEARTBEAT_PROMPT.contains("reply with exactly \"SILENT\""));
    }

    #[test]
    fn library_root_location_matches_upstream_confinement() {
        let temp = crate::server_lifecycle::normalize_real_path(
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir()),
        );
        let base = temp.join(format!(
            "synara-library-location-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let state = base.join("userdata");
        let groups = base.join("Documents").join("Synara").join("Groups");
        let studio = base.join("Documents").join("Synara").join("Studio");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&groups).unwrap();
        std::fs::create_dir_all(&studio).unwrap();
        let validate = |root: &Path, custom: bool, project: &str| {
            validate_library_root_location_at(root, &state, &groups, &studio, custom, project)
                .map_err(|error| error.0)
        };
        let reject = |root: &Path, custom: bool, project: &str, expected: &str| {
            let message = match validate(root, custom, project) {
                Ok(()) => panic!("expected rejection for {root:?} containing {expected:?}"),
                Err(message) => message,
            };
            assert!(
                message.contains(expected),
                "expected {expected:?} in {message:?} for {root:?}"
            );
        };

        let missing = base.join("missing-library");
        assert!(validate(&missing, true, "project-a").is_ok());

        reject(
            &state,
            true,
            "project-a",
            "cannot be the state directory or one of its ancestors",
        );
        reject(
            &base,
            true,
            "project-a",
            "cannot be the state directory or one of its ancestors",
        );
        reject(&groups, true, "project-a", "cannot be a workspace folder");
        reject(
            &groups.join("alpha-team"),
            true,
            "project-a",
            "cannot be a workspace folder",
        );
        reject(
            &groups.join("alpha-team").join("."),
            true,
            "project-a",
            "cannot be a workspace folder",
        );
        assert!(
            validate(&groups.join("alpha-team").join("nested"), true, "project-a").is_ok(),
            "only workspace roots and direct workspace children are forbidden"
        );

        reject(
            &state.join("project-context"),
            true,
            "project-a",
            "inside another hub's managed area",
        );
        reject(
            &state.join("project-context").join("project-b"),
            true,
            "project-a",
            "inside another hub's managed area",
        );
        assert!(
            validate(
                &state.join("project-context").join("project-a"),
                true,
                "project-a"
            )
            .is_ok(),
            "the current hub's managed area is not foreign"
        );

        let file_root = base.join("file-root");
        std::fs::write(&file_root, "x").unwrap();
        reject(&file_root, true, "project-a", "is not a directory");

        let foreign_marked = base.join("foreign-marked");
        std::fs::create_dir_all(&foreign_marked).unwrap();
        std::fs::write(
            foreign_marked.join(".synara-library"),
            "synara-library\nproject-b\n",
        )
        .unwrap();
        reject(
            &foreign_marked,
            true,
            "project-a",
            "already belongs to another hub",
        );
        std::fs::write(
            foreign_marked.join(".synara-library"),
            "synara-library\nproject-a\n",
        )
        .unwrap();
        assert!(validate(&foreign_marked, true, "project-a").is_ok());

        let foreign_git = base.join("foreign-git");
        std::fs::create_dir_all(foreign_git.join(".git")).unwrap();
        reject(
            &foreign_git,
            true,
            "project-a",
            "is a git repository that was not created by Synara",
        );
        assert!(validate(&foreign_git, false, "project-a").is_ok());

        let occupied = base.join("occupied");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("user-file.txt"), "x").unwrap();
        reject(
            &occupied,
            true,
            "project-a",
            "is not empty; pick an empty folder or a Synara-managed location",
        );

        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(validate(&empty, true, "project-a").is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn library_root_move_matches_upstream_copy_and_retry_semantics() {
        let temp = crate::server_lifecycle::normalize_real_path(
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir()),
        );
        let base = temp.join(format!(
            "synara-library-move-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let source = base.join("source");
        let destination = base.join("destination");
        assert_eq!(
            move_library_root(&source, &destination, "project-a").unwrap(),
            false,
            "a missing source is a no-op"
        );

        std::fs::create_dir_all(source.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested").join("artifact.txt"), "artifact").unwrap();
        std::fs::write(source.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            source.join(".synara-library"),
            "synara-library\nproject-a\n",
        )
        .unwrap();
        assert_eq!(
            move_library_root(&source, &destination, "project-a").unwrap(),
            true
        );
        assert_eq!(
            std::fs::read_to_string(destination.join("nested").join("artifact.txt")).unwrap(),
            "artifact"
        );
        assert_eq!(
            std::fs::read_to_string(destination.join(".git").join("HEAD")).unwrap(),
            "ref: refs/heads/main\n"
        );
        assert!(
            source.join("nested").join("artifact.txt").exists(),
            "the source tree is left behind as a usable copy"
        );
        assert_eq!(
            move_library_root(&source, &destination, "project-a").unwrap(),
            true,
            "a marker-bearing destination is an idempotent completed move"
        );
        let foreign = base.join("foreign-destination");
        std::fs::create_dir_all(foreign.join(".git")).unwrap();
        std::fs::write(
            foreign.join(".synara-library"),
            "synara-library\nproject-b\n",
        )
        .unwrap();
        let message = move_library_root(&source, &foreign, "project-a")
            .map_err(|error| error.0)
            .unwrap_err();
        assert!(message.contains("already belongs to another hub"));

        let occupied = base.join("occupied-destination");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("user.txt"), "user").unwrap();
        let message = move_library_root(&source, &occupied, "project-a")
            .map_err(|error| error.0)
            .unwrap_err();
        assert!(message.contains("already exists and is not empty"));

        let nested = source.join("nested-destination");
        let message = move_library_root(&source, &nested, "project-a")
            .map_err(|error| error.0)
            .unwrap_err();
        assert!(message.contains("nested inside the current library"));
        assert_eq!(
            move_library_root(&source, &source, "project-a").unwrap(),
            false
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn library_realpath_resolution_tracks_links_without_letting_them_escape() {
        let temp = crate::server_lifecycle::normalize_real_path(
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir()),
        );
        let base = temp.join(format!(
            "synara-library-realpath-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let root = base.join("root");
        let inside = root.join("inside");
        let outside = base.join("outside");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        #[cfg(windows)]
        let link_results = [
            std::os::windows::fs::symlink_dir(&inside, root.join("inside-link")),
            std::os::windows::fs::symlink_dir(&outside, root.join("outside-link")),
            std::os::windows::fs::symlink_dir(base.join("missing-target"), root.join("dangling")),
        ];
        #[cfg(unix)]
        let link_results = [
            std::os::unix::fs::symlink(&inside, root.join("inside-link")),
            std::os::unix::fs::symlink(&outside, root.join("outside-link")),
            std::os::unix::fs::symlink(base.join("missing-target"), root.join("dangling")),
        ];
        if link_results.iter().any(|result| result.is_err()) {
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        let resolved = resolve_library_create_target(&root, "inside-link/new/file.txt").unwrap();
        assert!(
            library_path_contains(&inside, &resolved),
            "an in-root directory symlink remains usable: {resolved:?}"
        );
        assert!(
            !root.join("inside-link").join("new").exists(),
            "create-target resolution does not materialize missing parents"
        );

        let write_target = resolve_library_write_target(&root, "fresh/nested/file.txt").unwrap();
        assert!(root.join("fresh").join("nested").is_dir());
        assert!(!write_target.exists());
        assert!(write_target.ends_with("file.txt"));

        let escaped = resolve_library_create_target(&root, "outside-link/file.txt")
            .map_err(|error| error.0)
            .unwrap_err();
        assert!(escaped.contains("escapes the library root"));
        let escaped_existing = resolve_library_target(&root, "outside-link")
            .map_err(|error| error.0)
            .unwrap_err();
        assert!(escaped_existing.contains("escapes the library root"));
        let dangling = resolve_library_create_target(&root, "dangling/file.txt")
            .map_err(|error| error.0)
            .unwrap_err();
        assert!(dangling.contains("Could not resolve"));

        let create_only = resolve_library_create_target(&root, "createonly/nested/file.txt").unwrap();
        assert!(create_only.ends_with("file.txt"));
        assert!(!root.join("createonly").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn memory_note_helpers_match_upstream() {
        assert_eq!(normalize_memory_note("Hello, World!"), "hello world");
        assert_eq!(
            memory_note_body("# Title\n\nSome note here"),
            "some note here"
        );
        assert_eq!(
            slugify_memory_title("Release Schedule!"),
            "release-schedule"
        );
        assert_eq!(slugify_memory_title(&"A".repeat(60)), "a".repeat(48));
        assert_eq!(slugify_memory_title("!!!"), "note");
        assert_eq!(sanitize_memory_title("a\n\tb"), "a b");
        assert!(group_memory_note_path("memory/2026-01-01-release-day.md"));
        assert!(group_memory_note_path("memory/2026-01-01-release-day-2.md"));
        assert!(!group_memory_note_path("memory/notes/2026-01-01-release.md"));
        assert!(!group_memory_note_path("memory/٢٠٢٦-01-01-release.md"));
    }

    #[test]
    fn memory_request_id_matches_contract_validation() {
        assert!(memory_request_id(&json!({})).unwrap().len() > 0);
        assert!(memory_request_id(&json!({"requestId": null})).is_ok());
        assert_eq!(
            memory_request_id(&json!({"requestId": "  req-1  "})).unwrap(),
            "req-1"
        );
        assert!(memory_request_id(&json!({"requestId": ""})).is_err());
        assert!(memory_request_id(&json!({"requestId": 7})).is_err());
        assert!(memory_request_id(&json!({"requestId": "x".repeat(257)})).is_err());
    }

    #[test]
    fn update_memory_index_ignores_missing_entry_on_forget() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_documents (
                project_id TEXT NOT NULL,
                logical_path TEXT NOT NULL,
                revision INTEGER NOT NULL,
                content TEXT NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_documents (project_id, logical_path, revision, content) \
             VALUES ('project-1', 'memory/MEMORY.md', 1, '# Memory\n')",
            [],
        )
        .unwrap();
        update_memory_index(
            &conn,
            "project-1",
            "memory/2026-01-01-missing.md",
            "",
            None,
        )
        .unwrap();
        let revisions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM project_agent_documents",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revisions, 1);
    }

    #[test]
    fn write_document_memory_acl_matches_upstream_rules() {
        assert!(can_write_memory_document(
            MEMORY_AUTO_DOCUMENT_PATH,
            "coordinator",
            Some("coord"),
        ));
        assert!(!can_write_memory_document(
            MEMORY_AUTO_DOCUMENT_PATH,
            "worker",
            Some("worker"),
        ));
        assert!(can_write_memory_document(
            "memory/notes/quick.md",
            "user",
            None,
        ));
        assert!(!can_write_memory_document(
            "memory/notes/quick.md",
            "coordinator",
            Some("coord"),
        ));
        assert!(can_write_memory_document(
            "memory/threads/worker.md",
            "worker",
            Some("worker"),
        ));
        assert!(can_write_memory_document(
            "memory/threads/member.md",
            "group-member",
            Some("member"),
        ));
        assert!(!can_write_memory_document(
            "memory/threads/member.md",
            "unmanaged",
            Some("member"),
        ));
        assert!(!can_write_memory_document(
            "memory/threads/other.md",
            "worker",
            Some("worker"),
        ));
        assert!(!can_write_memory_document(
            "memory/random.md",
            "coordinator",
            Some("coord"),
        ));
    }

    #[test]
    fn write_document_acl_errors_follow_upstream_precedence() {
        let generated = enforce_write_document_acl("overview.md", "worker", Some("worker"), false)
            .unwrap_err()
            .0;
        assert_eq!(generated, "Generated views cannot be overwritten directly.");
        let instructions = enforce_write_document_acl("instructions.md", "coordinator", Some("coord"), false)
            .unwrap_err()
            .0;
        assert_eq!(
            instructions,
            "Only the user can edit project instructions and notes."
        );
        let inbox = enforce_write_document_acl("inbox/other/result.md", "worker", Some("worker"), false)
            .unwrap_err()
            .0;
        assert_eq!(inbox, "Workers can only write their own inbox entries.");
        let curated = enforce_write_document_acl("docs/plan.md", "group-member", Some("member"), false)
            .unwrap_err()
            .0;
        assert_eq!(
            curated,
            "Only the user or the coordinator can rewrite curated project knowledge."
        );
        let freeform = enforce_write_document_acl("freeform.md", "unmanaged", Some("member"), false)
            .unwrap_err()
            .0;
        assert_eq!(freeform, "This thread has no write access to project documents.");
        let memory_revision = enforce_write_document_acl(
            MEMORY_AUTO_DOCUMENT_PATH,
            "coordinator",
            Some("coord"),
            false,
        )
        .unwrap_err()
        .0;
        assert_eq!(
            memory_revision,
            "Coordinator memory writes require the latest revision."
        );
    }

    #[test]
    fn library_entries_match_upstream_filtering_and_order() {
        let base = std::env::temp_dir().join(format!(
            "synara-library-list-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let root = base.join("library");
        std::fs::create_dir_all(root.join("zdir")).unwrap();
        std::fs::create_dir_all(root.join("adir")).unwrap();
        std::fs::write(root.join("visible.txt"), "visible").unwrap();
        std::fs::write(root.join(".visible"), "dotfile").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored").unwrap();
        std::fs::write(root.join(".synara-library"), "synara-library\n").unwrap();
        std::fs::write(root.join("thumbs.db"), "shown").unwrap();
        std::fs::write(root.join("Thumbs.db"), "ignored").unwrap();
        std::fs::write(root.join(".GITKEEP"), "shown").unwrap();
        std::fs::write(root.join("zdir").join("inside.txt"), "inside").unwrap();
        #[cfg(windows)]
        {
            let _ = std::os::windows::fs::symlink_file(
                root.join("visible.txt"),
                root.join("linked.txt"),
            );
        }
        let entries = read_library_entries(&root, "").unwrap();
        let names: Vec<&str> = entries
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert!(names.contains(&".visible"));
        assert!(names.contains(&"thumbs.db"));
        assert!(names.contains(&".GITKEEP"));
        assert!(!names.contains(&".gitignore"));
        assert!(!names.contains(&".synara-library"));
        assert!(!names.contains(&"Thumbs.db"));
        assert!(!names.contains(&"linked.txt"));
        let adir = names.iter().position(|name| *name == "adir").unwrap();
        let zdir = names.iter().position(|name| *name == "zdir").unwrap();
        let visible = names.iter().position(|name| *name == "visible.txt").unwrap();
        assert!(adir < zdir && zdir < visible);
        let nested = read_library_entries(&root, "zdir").unwrap();
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0]["relativePath"].as_str(), Some("zdir/inside.txt"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn workspace_root_comparison_matches_shared_normalization() {
        assert_eq!(normalize_root("C:\\Foo\\"), "c:/foo");
        assert_eq!(normalize_root("C:\\"), "c:/");
        assert!(root_within("c:/foo/bar", "C:/Foo"));
        assert!(root_within("/foo", "/"));
        assert!(!root_within("/a/apple", "/a/app"));
    }

    #[test]
    fn library_add_copy_tree_filters_skips_symlinks_and_enforces_bounds() {
        let base = std::env::temp_dir().join(format!(
            "synara-library-add-copy-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let source = base.join("source");
        let target = base.join("target");
        std::fs::create_dir_all(source.join(".git")).unwrap();
        std::fs::create_dir_all(source.join("node_modules").join("pkg")).unwrap();
        std::fs::write(source.join("keep.txt"), "keep").unwrap();
        std::fs::write(source.join(".git").join("config"), "secret").unwrap();
        std::fs::write(
            source.join("node_modules").join("pkg").join("index.js"),
            "module.exports=1",
        )
        .unwrap();
        std::fs::write(base.join("outside.txt"), "outside").unwrap();
        #[cfg(windows)]
        {
            let _ = std::os::windows::fs::symlink_file(
                base.join("outside.txt"),
                source.join("escape.txt"),
            );
        }
        let mut files = 0usize;
        let mut bytes = 0u64;
        copy_library_add_tree(&source, &target, false, &mut files, &mut bytes).unwrap();
        assert_eq!(std::fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");
        assert!(!target.join(".git").exists());
        assert!(!target.join("node_modules").exists());
        assert!(!target.join("escape.txt").exists());
        assert_eq!(files, 1);
        assert_eq!(bytes, 4);

        let bounded_source = base.join("bounded-source");
        std::fs::create_dir_all(&bounded_source).unwrap();
        std::fs::write(bounded_source.join("one.txt"), "1").unwrap();
        std::fs::write(bounded_source.join("two.txt"), "2").unwrap();
        let mut files = 9_999usize;
        let mut bytes = 0u64;
        let error = copy_library_add_tree(
            &bounded_source,
            &base.join("bounded-target"),
            false,
            &mut files,
            &mut bytes,
        )
        .unwrap_err();
        assert_eq!(error, "A library add is limited to 10000 files.");

        let mut files = 0usize;
        let mut bytes = 256 * 1024 * 1024 - 1;
        let error = copy_library_add_tree(
            &bounded_source,
            &base.join("bytes-target"),
            false,
            &mut files,
            &mut bytes,
        )
        .unwrap_err();
        assert_eq!(error, "A library add is limited to 256 MB total.");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn library_push_validation_redaction_and_invalid_record_match_upstream() {
        assert!(valid_library_remote_url("https://example.invalid/owner/repo.git"));
        assert!(valid_library_remote_url("ssh://git@example.invalid/owner/repo.git"));
        assert!(valid_library_remote_url("git@example.invalid:owner/repo.git"));
        assert!(!valid_library_remote_url("C:/libraries/repo.git"));
        assert!(!valid_library_remote_url("ftp://example.invalid/repo.git"));
        assert!(!valid_library_remote_url("https://example.invalid/repo with spaces.git"));
        assert_eq!(
            redact_remote_urls_in_text(
                "fatal: https://user:secret@example.invalid/x and ssh://key@example.invalid/y"
            ),
            "fatal: https://example.invalid/x and ssh://example.invalid/y"
        );

        let base = std::env::temp_dir().join(format!(
            "synara-library-push-test-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        std::fs::create_dir_all(base.join(".git")).unwrap();
        push_library_if_configured(&base, Some("C:/local/bare.git".to_string()), true);
        let record = read_library_push_record(&base).unwrap();
        assert_eq!(record.fail_count, 1);
        assert_eq!(
            record.error.as_deref(),
            Some(
                "The library remote URL must start with https:// or ssh:// or use git@host:path form."
            )
        );
        assert!(!record.at.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keyed_library_locks_are_fifo_and_drop_unused_entries() {
        let key = format!(
            "synara-library-lock-test-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let first = acquire_keyed_library_lock(KeyedLibraryLockKind::RootContents, key.clone());
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut threads = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for index in 1..=2usize {
            let key = key.clone();
            let order = Arc::clone(&order);
            threads.push(std::thread::spawn(move || {
                let _permit =
                    acquire_keyed_library_lock(KeyedLibraryLockKind::RootContents, key);
                lock_recover(&order).push(index);
            }));
            let expected_ticket = index as u64;
            while lock_recover(&first.entry.state).next_ticket <= expected_ticket {
                assert!(
                    std::time::Instant::now() < deadline,
                    "queued library lock waiters did not register"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert!(lock_recover(&order).is_empty());
        drop(first);
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock_recover(&order), vec![1, 2]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while keyed_library_locks(KeyedLibraryLockKind::RootContents)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&key)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "unused keyed library lock was not dropped"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let root = std::env::temp_dir().join("synara-library-lock-same-root");
        let permits = acquire_library_queue_locks(&[&root, &root]);
        assert_eq!(permits.len(), 1);
    }
}

#[cfg(test)]
mod overview_tests {
    use super::*;

    fn overview_test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_configs (
                project_id TEXT PRIMARY KEY, coordinator_thread_id TEXT NOT NULL,
                coordinator_name TEXT NOT NULL, coordinator_model_selection_json TEXT,
                coordinator_provider_options_json TEXT, worker_routing_json TEXT,
                limits_json TEXT, capture_enabled INTEGER NOT NULL, enabled INTEGER NOT NULL,
                automation_id TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL, disabled_at TEXT, goal TEXT, icon TEXT,
                coordinator_icon TEXT, coordinator_color TEXT,
                auto_memory_enabled INTEGER NOT NULL, library_path TEXT,
                library_remote_url TEXT, library_push_on_change INTEGER NOT NULL,
                paused_at TEXT, archived_at TEXT, paused_automation_ids TEXT
            );
            CREATE TABLE project_agent_linked_projects (
                project_id TEXT NOT NULL, linked_project_id TEXT NOT NULL, created_at TEXT,
                PRIMARY KEY (project_id, linked_project_id)
            );
            CREATE TABLE project_agent_goals (
                goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                acceptance_criteria TEXT, limits_json TEXT, status TEXT NOT NULL,
                continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_digests (
                project_id TEXT PRIMARY KEY, summary TEXT NOT NULL, focus_items_json TEXT NOT NULL,
                coverage_from_sequence INTEGER NOT NULL, coverage_to_sequence INTEGER NOT NULL,
                historical_coverage TEXT NOT NULL, summarized_thread_count INTEGER NOT NULL,
                pending_thread_count INTEGER NOT NULL, generation_state TEXT NOT NULL,
                generated_at TEXT, last_good_at TEXT, last_error TEXT
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT NOT NULL,
                title TEXT NOT NULL, description TEXT, acceptance_criteria TEXT,
                status TEXT NOT NULL, assigned_thread_id TEXT, repair_count INTEGER NOT NULL,
                archived_at TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_task_dependencies (
                task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL, project_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_activity (
                activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_managed_workers (
                project_id TEXT NOT NULL, thread_id TEXT PRIMARY KEY, batch_id TEXT,
                request_id TEXT, title TEXT, task_id TEXT, settled_at TEXT,
                settle_outcome TEXT, waiting_since TEXT, stuck_kind TEXT, stuck_since TEXT,
                task_prompt TEXT, recovery_episode TEXT, recovery_step INTEGER NOT NULL,
                nudge_at TEXT, recoveries_used INTEGER NOT NULL, needs_you INTEGER NOT NULL,
                needs_you_at TEXT, active_turn_origin TEXT, active_turn_command_id TEXT,
                result_summary TEXT, result_at TEXT, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT, archived_at TEXT,
                pending_approval_count INTEGER, pending_user_input_count INTEGER,
                latest_turn_id TEXT
            );
            CREATE TABLE projection_thread_sessions (thread_id TEXT PRIMARY KEY, status TEXT);
            CREATE TABLE project_agent_work_items (
                sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                work_item_id TEXT NOT NULL UNIQUE,
                project_id TEXT NOT NULL,
                scope_key TEXT NOT NULL,
                task_index INTEGER NOT NULL,
                state TEXT NOT NULL,
                worker_thread_id TEXT,
                slot_held INTEGER NOT NULL DEFAULT 0,
                revision INTEGER NOT NULL,
                record_json TEXT NOT NULL,
                UNIQUE (project_id, scope_key, task_index)
            );
            CREATE TABLE projection_turns (
                turn_id TEXT PRIMARY KEY, thread_id TEXT, state TEXT, started_at TEXT,
                completed_at TEXT, requested_at TEXT
            );
            INSERT INTO project_agent_configs
                (project_id, coordinator_thread_id, coordinator_name,
                 coordinator_model_selection_json, limits_json, capture_enabled, enabled,
                 revision, created_at, updated_at, auto_memory_enabled, library_path,
                 library_remote_url, library_push_on_change, paused_automation_ids)
                VALUES ('hub-1','coord-1','Coordinator',
                        '{\"provider\":\"codex\",\"model\":\"m\"}',
                        '{\"maxConcurrentWorkers\":8}',1,1,1,
                        '2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z',0,
                        '/custom/library','https://example.invalid/lib.git',1,'[]');
            INSERT INTO project_agent_linked_projects VALUES
                ('hub-1','repo-1','2026-01-01T00:00:00.000Z');
            INSERT INTO project_agent_goals
                (goal_id, project_id, objective, authorization_source, scope_version,
                 status, continuation_count, worker_creation_count, authorized_at,
                 revision, created_at, updated_at)
                VALUES ('goal-1','hub-1','Ship parity','user',1,'active',0,0,
                        '2026-01-01T00:00:00.000Z',1,
                        '2026-01-01T00:00:00.000Z','2026-01-02T00:00:00.000Z');
            INSERT INTO project_agent_digests
                (project_id, summary, focus_items_json, coverage_from_sequence,
                 coverage_to_sequence, historical_coverage, summarized_thread_count,
                 pending_thread_count, generation_state, generated_at, last_good_at,
                 last_error)
                VALUES ('hub-1','Coordinator is ready.','[]',0,0,'none',1,0,'idle',
                        '2026-01-02T00:00:00.000Z','2026-01-02T00:00:00.000Z',NULL);
            INSERT INTO project_agent_tasks
                (task_id, project_id, goal_id, title, status, repair_count, revision,
                 created_at, updated_at)
                VALUES ('task-1','hub-1','goal-1','Blocked task','blocked',0,1,
                        '2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z');
            INSERT INTO project_agent_activity
                (activity_id, project_id, sequence, kind, actor_kind, goal_id, task_id,
                 summary, created_at)
                VALUES ('act-1','hub-1',1,'task-created','user','goal-1','task-1',
                        'Created task: Blocked task','2026-01-01T00:00:00.000Z');
            INSERT INTO project_agent_managed_workers
                (project_id, thread_id, batch_id, request_id, title, recovery_step,
                 recoveries_used, needs_you, created_at, updated_at)
                VALUES ('hub-1','worker-1','batch-1','req-1','Worker',0,0,1,
                        '2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z');
            INSERT INTO projection_threads
                (thread_id, project_id, archived_at, pending_approval_count,
                 pending_user_input_count, latest_turn_id)
                VALUES ('coord-1','hub-1',NULL,0,0,NULL);
            INSERT INTO projection_thread_sessions VALUES ('coord-1','idle');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn overview_masks_library_fields_for_non_user_principals() {
        let config = json!({
            "projectId": "hub-1",
            "libraryPath": "/custom/library",
            "libraryRemoteUrl": "https://example.invalid/lib.git",
            "libraryPushOnChange": true,
            "coordinatorName": "Coordinator",
        });
        let for_user = mask_overview_config(config.clone(), Some("user"));
        assert_eq!(for_user["libraryPath"], json!("/custom/library"));
        assert_eq!(for_user["libraryPushOnChange"], json!(true));
        let internal = mask_overview_config(config.clone(), None);
        assert_eq!(
            internal["libraryRemoteUrl"],
            json!("https://example.invalid/lib.git")
        );
        for kind in ["coordinator", "worker", "group-member", "unmanaged"] {
            let masked = mask_overview_config(config.clone(), Some(kind));
            assert!(masked.get("libraryPath").is_none(), "{kind} sees libraryPath");
            assert!(
                masked.get("libraryRemoteUrl").is_none(),
                "{kind} sees libraryRemoteUrl"
            );
            assert!(
                masked.get("libraryPushOnChange").is_none(),
                "{kind} sees libraryPushOnChange"
            );
            assert_eq!(masked["coordinatorName"], json!("Coordinator"));
        }
    }

    #[test]
    fn build_overview_matches_upstream_shape_and_masking() {
        let conn = overview_test_conn();
        let coordinator = build_overview(&conn, "hub-1", Some("coordinator")).unwrap();
        assert_eq!(coordinator["projectId"], json!("hub-1"));
        assert_eq!(coordinator["configured"], json!(true));
        assert_eq!(coordinator["linkedProjectIds"], json!(["repo-1"]));
        assert_eq!(coordinator["goal"]["id"], json!("goal-1"));
        assert_eq!(coordinator["goal"]["objective"], json!("Ship parity"));
        assert_eq!(coordinator["digest"]["summary"], json!("Coordinator is ready."));
        assert_eq!(coordinator["blockers"][0]["taskId"], json!("task-1"));
        assert_eq!(coordinator["blockers"][0]["reason"], json!("Blocked"));
        assert_eq!(coordinator["recentOutcomes"][0]["id"], json!("act-1"));
        assert_eq!(coordinator["workers"][0]["threadId"], json!("worker-1"));
        assert_eq!(coordinator["workers"][0]["needsYou"], json!(true));
        assert_eq!(coordinator["hubWorkItems"], json!([]));
        assert_eq!(coordinator["coordinatorStatus"], json!("running"));
        let masked = coordinator["config"].as_object().unwrap();
        assert!(!masked.contains_key("libraryPath"));
        assert!(!masked.contains_key("libraryRemoteUrl"));
        assert!(!masked.contains_key("libraryPushOnChange"));
        assert_eq!(masked["coordinatorName"], json!("Coordinator"));

        let user = build_overview(&conn, "hub-1", Some("user")).unwrap();
        assert_eq!(user["config"]["libraryPath"], json!("/custom/library"));
        assert_eq!(
            user["config"]["libraryRemoteUrl"],
            json!("https://example.invalid/lib.git")
        );
        assert_eq!(user["config"]["libraryPushOnChange"], json!(true));

        let unconfigured = build_overview(&conn, "hub-missing", Some("coordinator")).unwrap();
        assert_eq!(unconfigured["configured"], json!(false));
        assert_eq!(unconfigured["config"], Value::Null);
        assert_eq!(unconfigured["coordinatorStatus"], json!("unconfigured"));
    }

    #[test]
    fn build_overview_lists_hub_work_items_in_sequence_order() {
        let conn = overview_test_conn();
        let first = json!({
            "workItemId": "hub-work-1",
            "sourceThreadId": "coord-1",
            "sourceMessageId": null,
            "title": "Fix parity",
            "workerThreadId": "worker-1",
            "state": "working",
            "queueReason": null,
            "resultSummary": null,
            "progress": {"revision": 2, "steps": [{"id": "read", "text": "Read", "status": "completed"}]},
            "revision": 3,
            "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-02T00:00:00.000Z",
            "taskKey": "fix-parity",
            "routingReason": "matches worker"
        });
        let second = json!({
            "id": "hub-work-2",
            "sourceThreadId": "coord-1",
            "sourceMessageId": "msg-1",
            "title": "Queued work",
            "workerThreadId": null,
            "state": "queued",
            "queueReason": "Waiting for an available worker slot",
            "resultSummary": null,
            "progress": null,
            "revision": 0,
            "createdAt": "2026-01-03T00:00:00.000Z",
            "updatedAt": "2026-01-03T00:00:00.000Z"
        });
        conn.execute(
            "INSERT INTO project_agent_work_items (work_item_id, project_id, scope_key, \
             task_index, state, worker_thread_id, slot_held, revision, record_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                "hub-work-1",
                "hub-1",
                "scope-1",
                0,
                "working",
                Some("worker-1"),
                1,
                3,
                first.to_string(),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_work_items (work_item_id, project_id, scope_key, \
             task_index, state, worker_thread_id, slot_held, revision, record_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                "hub-work-2",
                "hub-1",
                "scope-2",
                0,
                "queued",
                Option::<String>::None,
                0,
                0,
                second.to_string(),
            ],
        )
        .unwrap();

        let overview = build_overview(&conn, "hub-1", Some("user")).unwrap();
        let items = overview["hubWorkItems"].as_array().unwrap();
        assert_eq!(items.len(), 2);

        assert_eq!(items[0]["id"], json!("hub-work-1"));
        assert_eq!(items[0]["sourceThreadId"], json!("coord-1"));
        assert_eq!(items[0]["sourceMessageId"], Value::Null);
        assert_eq!(items[0]["title"], json!("Fix parity"));
        assert_eq!(items[0]["workerThreadId"], json!("worker-1"));
        assert_eq!(items[0]["state"], json!("working"));
        assert_eq!(items[0]["revision"], json!(3));
        assert_eq!(items[0]["progress"]["revision"], json!(2));
        assert_eq!(items[0]["taskKey"], json!("fix-parity"));
        assert_eq!(items[0]["routingReason"], json!("matches worker"));

        assert_eq!(items[1]["id"], json!("hub-work-2"));
        assert_eq!(items[1]["sourceMessageId"], json!("msg-1"));
        assert_eq!(items[1]["workerThreadId"], Value::Null);
        assert_eq!(items[1]["state"], json!("queued"));
        assert_eq!(
            items[1]["queueReason"],
            json!("Waiting for an available worker slot")
        );
        assert!(items[1].get("taskKey").is_none());
        assert!(items[1].get("routingReason").is_none());
    }
}

#[cfg(test)]
mod list_tasks_tool_tests {
    use super::*;

    fn list_tasks_test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT NOT NULL,
                title TEXT NOT NULL, description TEXT, acceptance_criteria TEXT,
                status TEXT NOT NULL, assigned_thread_id TEXT, repair_count INTEGER NOT NULL,
                archived_at TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_task_dependencies (
                task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL, project_id TEXT NOT NULL
            );
            INSERT INTO project_agent_tasks
                (task_id, project_id, goal_id, title, description, acceptance_criteria, status,
                 assigned_thread_id, repair_count, archived_at, revision, created_at, updated_at)
                VALUES
                ('task-b','hub-1','goal-1','Older','desc','crit','ready','thread-1',0,NULL,2,
                 '2026-01-01T00:00:00.000Z','2026-01-03T00:00:00.000Z'),
                ('task-a','hub-1','goal-1','Tied B',NULL,NULL,'planned',NULL,1,NULL,1,
                 '2026-01-02T00:00:00.000Z','2026-01-02T00:00:00.000Z'),
                ('task-z','hub-1','goal-1','Tied A',NULL,NULL,'blocked',NULL,0,NULL,1,
                 '2026-01-02T00:00:00.000Z','2026-01-02T00:00:00.000Z'),
                ('task-arch','hub-1','goal-1','Archived',NULL,NULL,'done',NULL,0,
                 '2026-01-04T00:00:00.000Z',1,'2026-01-04T00:00:00.000Z','2026-01-04T00:00:00.000Z'),
                ('task-other-goal','hub-1','goal-2','Other goal',NULL,NULL,'ready',NULL,0,NULL,1,
                 '2026-01-05T00:00:00.000Z','2026-01-05T00:00:00.000Z');
            INSERT INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id)
                VALUES ('task-a','task-b','hub-1');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn list_tasks_input_matches_contract_validation() {
        let parsed = parse_list_tasks_input(&json!({"projectId":" hub-1 "})).unwrap();
        assert_eq!(parsed.project_id, "hub-1");
        assert!(parsed.goal_id.is_none());
        assert!(!parsed.include_archived);
        assert_eq!(parsed.limit, 50);
        assert!(parsed.cursor.is_none());

        let cursor = encode_cursor("2026-01-02T00:00:00.000Z", "task-a", None);
        let parsed = parse_list_tasks_input(&json!({
            "projectId": "hub-1",
            "goalId": " goal-1 ",
            "cursor": format!(" {} ", cursor),
            "limit": 100,
            "includeArchived": true,
        }))
        .unwrap();
        assert_eq!(parsed.goal_id.as_deref(), Some("goal-1"));
        assert_eq!(parsed.limit, 100);
        assert!(parsed.include_archived);
        let decoded = parsed.cursor.unwrap();
        assert_eq!(decoded.created_at, "2026-01-02T00:00:00.000Z");
        assert_eq!(decoded.id, "task-a");

        for invalid in [
            json!({}),
            json!({"projectId": null}),
            json!({"projectId": 7}),
            json!({"projectId": "   "}),
            json!({"projectId": "hub-1", "goalId": null}),
            json!({"projectId": "hub-1", "goalId": "  "}),
            json!({"projectId": "hub-1", "cursor": ""}),
            json!({"projectId": "hub-1", "cursor": 4}),
            json!({"projectId": "hub-1", "limit": 0}),
            json!({"projectId": "hub-1", "limit": 101}),
            json!({"projectId": "hub-1", "limit": 2.5}),
            json!({"projectId": "hub-1", "limit": "10"}),
            json!({"projectId": "hub-1", "limit": null}),
            json!({"projectId": "hub-1", "includeArchived": "yes"}),
            json!({"projectId": "hub-1", "includeArchived": null}),
        ] {
            let error = parse_list_tasks_input(&invalid).err().unwrap().0;
            assert!(
                error.starts_with("Invalid tool input: "),
                "unexpected error {error:?} for {invalid}"
            );
        }

        // Malformed cursor payloads decode to no cursor, matching upstream
        // decodeProjectAgentListCursor returning null.
        let malformed =
            parse_list_tasks_input(&json!({"projectId":"hub-1","cursor":"not-a-cursor"})).unwrap();
        assert!(malformed.cursor.is_none());
    }

    #[test]
    fn list_tasks_result_matches_shape_order_and_pagination() {
        let conn = list_tasks_test_conn();
        let query = parse_list_tasks_input(&json!({
            "projectId": "hub-1",
            "goalId": "goal-1",
            "limit": 2,
        }))
        .unwrap();
        let result = list_tasks_result(&conn, &query).unwrap();
        let tasks = result["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        // ORDER BY created_at DESC, task_id DESC.
        assert_eq!(tasks[0]["id"], json!("task-z"));
        assert_eq!(tasks[1]["id"], json!("task-a"));
        assert!(result["nextCursor"].is_string());

        // Full ProjectTask response shape.
        let task = &tasks[1];
        for key in [
            "id",
            "projectId",
            "goalId",
            "title",
            "description",
            "acceptanceCriteria",
            "status",
            "assignedThreadId",
            "repairCount",
            "archivedAt",
            "revision",
            "createdAt",
            "updatedAt",
            "dependsOnTaskIds",
        ] {
            assert!(task.get(key).is_some(), "missing {key} in {task}");
        }
        assert_eq!(task["dependsOnTaskIds"], json!(["task-b"]));
        assert_eq!(task["repairCount"], json!(1));

        // Follow the cursor to the next page.
        let cursor = result["nextCursor"].as_str().unwrap();
        let next = parse_list_tasks_input(&json!({
            "projectId": "hub-1",
            "goalId": "goal-1",
            "limit": 2,
            "cursor": cursor,
        }))
        .unwrap();
        let next_result = list_tasks_result(&conn, &next).unwrap();
        let next_tasks = next_result["tasks"].as_array().unwrap();
        assert_eq!(next_tasks.len(), 1);
        assert_eq!(next_tasks[0]["id"], json!("task-b"));
        assert!(next_result["nextCursor"].is_null());

        // Archived rows appear only when requested.
        let visible = list_tasks_result(
            &conn,
            &parse_list_tasks_input(&json!({"projectId":"hub-1","includeArchived":false})).unwrap(),
        )
        .unwrap();
        assert!(visible["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["archivedAt"].is_null()));
        let archived = list_tasks_result(
            &conn,
            &parse_list_tasks_input(&json!({"projectId":"hub-1","includeArchived":true})).unwrap(),
        )
        .unwrap();
        assert!(archived["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == json!("task-arch")));
    }
}

#[cfg(test)]
mod read_document_tool_tests {
    use super::*;

    fn hash(content: &str) -> String {
        format!("{:x}", Sha256::digest(content.as_bytes()))
    }

    fn read_document_test_conn(project_id: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_document_heads (
                project_id TEXT NOT NULL, logical_path TEXT NOT NULL, revision INTEGER NOT NULL,
                content_hash TEXT, disk_hash TEXT, conflict_pending INTEGER NOT NULL,
                updated_at TEXT, PRIMARY KEY (project_id, logical_path)
            );
            CREATE TABLE project_agent_documents (
                revision_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, logical_path TEXT NOT NULL,
                revision INTEGER NOT NULL, content TEXT NOT NULL, content_hash TEXT,
                author_kind TEXT, author_thread_id TEXT, sources_json TEXT, created_at TEXT
            );",
        )
        .unwrap();
        let old = "# Guide\n\nOld\n";
        let new = "# Guide\n\nNew\n";
        conn.execute(
            "INSERT INTO project_agent_documents VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                "rev-1",
                project_id,
                "docs/guide.md",
                1,
                old,
                hash(old),
                "user",
                Option::<String>::None,
                "[]",
                "2026-01-01T00:00:00.000Z",
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_documents VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                "rev-2",
                project_id,
                "docs/guide.md",
                2,
                new,
                hash(new),
                "coordinator",
                Some("thread-c"),
                "[{\"path\":\"docs/guide.md\"}]",
                "2026-01-02T00:00:00.000Z",
            ],
        )
        .unwrap();
        // A decoy in another project must never leak into this history.
        conn.execute(
            "INSERT INTO project_agent_documents VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            rusqlite::params![
                "rev-other",
                "other-hub",
                "docs/guide.md",
                5,
                "other",
                hash("other"),
                "user",
                Option::<String>::None,
                "[]",
                "2026-01-05T00:00:00.000Z",
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_document_heads VALUES (?1,?2,?3,?4,?4,0,?5)",
            rusqlite::params![
                project_id,
                "docs/guide.md",
                2,
                hash(new),
                "2026-01-02T00:00:00.000Z",
            ],
        )
        .unwrap();
        conn
    }

    #[test]
    fn read_document_input_matches_contract_validation() {
        let parsed = parse_read_document_input(&json!({
            "projectId": " hub-1 ",
            "logicalPath": " docs/guide.md ",
        }))
        .unwrap();
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.logical_path, "docs/guide.md");
        assert!(parsed.revision.is_none());

        let parsed = parse_read_document_input(&json!({
            "projectId": "hub-1",
            "logicalPath": "docs/guide.md",
            "revision": 2,
        }))
        .unwrap();
        assert_eq!(parsed.revision, Some(2));

        // Integral JSON floats decode as PositiveInt, matching Effect's Int check.
        let parsed = parse_read_document_input(&json!({
            "projectId": "hub-1",
            "logicalPath": "docs/guide.md",
            "revision": 2.0,
        }))
        .unwrap();
        assert_eq!(parsed.revision, Some(2));

        // logicalPath max length is 512 characters.
        let at_limit = "a".repeat(512);
        assert!(parse_read_document_input(&json!({
            "projectId": "hub-1",
            "logicalPath": at_limit,
        }))
        .is_ok());

        for invalid in [
            json!({}),
            json!({"projectId": null, "logicalPath": "docs/guide.md"}),
            json!({"projectId": 7, "logicalPath": "docs/guide.md"}),
            json!({"projectId": "   ", "logicalPath": "docs/guide.md"}),
            json!({"projectId": "hub-1"}),
            json!({"projectId": "hub-1", "logicalPath": null}),
            json!({"projectId": "hub-1", "logicalPath": 7}),
            json!({"projectId": "hub-1", "logicalPath": "   "}),
            json!({"projectId": "hub-1", "logicalPath": "a".repeat(513)}),
            json!({"projectId": "hub-1", "logicalPath": "docs/guide.md", "revision": 0}),
            json!({"projectId": "hub-1", "logicalPath": "docs/guide.md", "revision": -1}),
            json!({"projectId": "hub-1", "logicalPath": "docs/guide.md", "revision": 2.5}),
            json!({"projectId": "hub-1", "logicalPath": "docs/guide.md", "revision": "2"}),
            json!({"projectId": "hub-1", "logicalPath": "docs/guide.md", "revision": null}),
        ] {
            let error = parse_read_document_input(&invalid).err().unwrap().0;
            assert!(
                error.starts_with("Invalid tool input: "),
                "unexpected error {error:?} for {invalid}"
            );
        }
    }

    #[test]
    fn read_document_path_normalization_matches_shared_rules() {
        assert_eq!(normalize_doc_path("docs/guide.md").unwrap(), "docs/guide.md");
        assert_eq!(normalize_doc_path("./notes.md").unwrap(), "notes.md");
        assert_eq!(normalize_doc_path("docs\\guide.md").unwrap(), "docs/guide.md");

        assert_eq!(
            normalize_doc_path("../secret.md").unwrap_err().0,
            "Document path rejects segment \"..\"."
        );
        assert_eq!(
            normalize_doc_path("/etc/passwd").unwrap_err().0,
            "Document path must be relative."
        );
        assert_eq!(
            normalize_doc_path("docs/../../escape.md").unwrap_err().0,
            "Document path rejects segment \"..\"."
        );
        assert_eq!(
            normalize_doc_path("   ").unwrap_err().0,
            "Document path is empty."
        );
    }

    #[test]
    fn read_document_result_matches_head_document_history_shape() {
        let project_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let conn = read_document_test_conn(&project_id);
        let newest = read_document_result(&conn, &project_id, "docs/guide.md", None).unwrap();

        let head = &newest["head"];
        for key in [
            "projectId",
            "logicalPath",
            "revision",
            "contentHash",
            "diskHash",
            "conflictPending",
            "updatedAt",
        ] {
            assert!(head.get(key).is_some(), "missing head.{key} in {newest}");
        }
        assert_eq!(head["projectId"], json!(project_id));
        assert_eq!(head["logicalPath"], json!("docs/guide.md"));
        assert_eq!(head["revision"], json!(2));
        assert_eq!(head["contentHash"], json!(hash("# Guide\n\nNew\n")));
        assert_eq!(head["updatedAt"], json!("2026-01-02T00:00:00.000Z"));
        assert!(!head["conflictPending"].as_bool().unwrap());

        let document = &newest["document"];
        for key in [
            "id",
            "projectId",
            "logicalPath",
            "revision",
            "content",
            "contentHash",
            "authorKind",
            "authorThreadId",
            "sources",
            "createdAt",
        ] {
            assert!(
                document.get(key).is_some(),
                "missing document.{key} in {newest}"
            );
        }
        assert_eq!(document["id"], json!("rev-2"));
        assert_eq!(document["revision"], json!(2));
        assert_eq!(document["content"], json!("# Guide\n\nNew\n"));
        assert_eq!(document["authorKind"], json!("coordinator"));
        assert_eq!(document["authorThreadId"], json!("thread-c"));
        assert_eq!(document["sources"], json!([{"path": "docs/guide.md"}]));
        assert_eq!(document["createdAt"], json!("2026-01-02T00:00:00.000Z"));

        let history = newest["history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["revision"], json!(2));
        assert_eq!(history[1]["revision"], json!(1));
        assert_eq!(history[1]["authorKind"], json!("user"));
        for entry in history {
            for key in ["revision", "contentHash", "authorKind", "createdAt"] {
                assert!(entry.get(key).is_some(), "missing history.{key} in {entry}");
            }
        }

        // A specific revision returns that document while head stays latest.
        let first = read_document_result(&conn, &project_id, "docs/guide.md", Some(1)).unwrap();
        assert_eq!(first["head"]["revision"], json!(2));
        assert_eq!(first["document"]["revision"], json!(1));
        assert_eq!(first["document"]["content"], json!("# Guide\n\nOld\n"));
        assert_eq!(first["document"]["authorKind"], json!("user"));
        assert!(first["document"]["authorThreadId"].is_null());
        assert_eq!(first["history"].as_array().unwrap().len(), 2);

        let missing = read_document_result(&conn, &project_id, "docs/missing.md", None)
            .unwrap_err()
            .0;
        assert_eq!(missing, "Document was not found.");

        let missing_revision =
            read_document_result(&conn, &project_id, "docs/guide.md", Some(9))
                .unwrap_err()
                .0;
        assert_eq!(missing_revision, "Document revision was not found.");
    }

    #[test]
    fn require_project_access_matches_principal_rules() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, workspace_root TEXT, deleted_at TEXT
            );",
        )
        .unwrap();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        let hub_root = groups.join(&hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group',?2,NULL)",
            rusqlite::params![hub_id, hub_root.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_projects VALUES ('repo-1','repo',?1,NULL)",
            rusqlite::params![
                std::env::temp_dir().join("read-doc-repo").to_string_lossy()
            ],
        )
        .unwrap();

        let worker = ProjectAgentThreadPrincipal {
            kind: "worker".to_string(),
            project_id: hub_id.clone(),
            task_id: None,
        };
        assert!(require_project_access(&conn, &worker, &hub_id).is_ok());
        assert_eq!(
            require_project_access(&conn, &worker, "other-hub")
                .unwrap_err()
                .0,
            "This thread cannot access another project's coordinator."
        );

        let user = ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: "ignored".to_string(),
            task_id: None,
        };
        assert!(require_project_access(&conn, &user, &hub_id).is_ok());
        assert_eq!(
            require_project_access(&conn, &user, "missing-hub")
                .unwrap_err()
                .0,
            "Project \"missing-hub\" was not found."
        );
        assert_eq!(
            require_project_access(&conn, &user, "repo-1").unwrap_err().0,
            "The coordinator is only available on hubs."
        );
    }
}

#[cfg(test)]
mod group_thread_tests {
    use super::*;

    fn new_hub_project(conn: &Connection, hub_id: &str) {
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
            rusqlite::params![hub_id, groups.join(hub_id).to_string_lossy()],
        )
        .unwrap();
    }

    fn group_thread_test_conn() -> (Connection, String, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_configs (
                project_id TEXT PRIMARY KEY, coordinator_thread_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_thread_index (
                project_id TEXT NOT NULL, thread_id TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (project_id, thread_id)
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                assigned_thread_id TEXT, status TEXT NOT NULL,
                archived_at TEXT, created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_managed_workers (
                project_id TEXT NOT NULL, thread_id TEXT PRIMARY KEY,
                needs_you INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                title TEXT NOT NULL, archived_at TEXT, updated_at TEXT NOT NULL,
                deleted_at TEXT, pending_approval_count INTEGER,
                pending_user_input_count INTEGER, last_known_pr_json TEXT
            );
            CREATE TABLE projection_thread_sessions (thread_id TEXT PRIMARY KEY, status TEXT);
            CREATE TABLE projection_turns (
                row_id INTEGER PRIMARY KEY AUTOINCREMENT, thread_id TEXT NOT NULL,
                turn_id TEXT, state TEXT NOT NULL, requested_at TEXT NOT NULL,
                started_at TEXT, completed_at TEXT
            );",
        )
        .unwrap();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let repo_id = format!("repo-{}", crate::orchestration_engine::uuid_v4());
        new_hub_project(&conn, &hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'repo','Repo',?2,NULL)",
            rusqlite::params![repo_id, std::env::temp_dir().to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_configs VALUES (?1,'coord-1')",
            [&hub_id],
        )
        .unwrap();
        (conn, hub_id, repo_id)
    }

    fn coordinator(hub_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "coordinator".to_string(),
            project_id: hub_id.to_string(),
            task_id: None,
        }
    }

    #[test]
    fn list_group_threads_requires_the_hub_coordinator() {
        let (conn, hub_id, repo_id) = group_thread_test_conn();

        for principal in [
            ProjectAgentThreadPrincipal {
                kind: "worker".to_string(),
                project_id: hub_id.clone(),
                task_id: None,
            },
            ProjectAgentThreadPrincipal {
                kind: "group-member".to_string(),
                project_id: hub_id.clone(),
                task_id: None,
            },
            ProjectAgentThreadPrincipal {
                kind: "user".to_string(),
                project_id: "ignored".to_string(),
                task_id: None,
            },
            ProjectAgentThreadPrincipal {
                kind: "coordinator".to_string(),
                project_id: repo_id.clone(),
                task_id: None,
            },
        ] {
            assert_eq!(
                list_group_threads_result(&conn, &principal, &hub_id)
                    .unwrap_err()
                    .0,
                "Only the hub's coordinator can list hub threads."
            );
        }

        assert_eq!(
            list_group_threads_result(&conn, &coordinator("missing-hub"), "missing-hub")
                .unwrap_err()
                .0,
            "Project \"missing-hub\" was not found."
        );
        assert_eq!(
            list_group_threads_result(&conn, &coordinator(&repo_id), &repo_id)
                .unwrap_err()
                .0,
            "The coordinator is only available on hubs."
        );

        let unconfigured = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        new_hub_project(&conn, &unconfigured);
        assert_eq!(
            list_group_threads_result(&conn, &coordinator(&unconfigured), &unconfigured)
                .unwrap_err()
                .0,
            "Project Coordinator is not configured."
        );
    }

    #[test]
    fn list_group_threads_maps_rows_to_upstream_shape_and_order() {
        let (conn, hub_id, repo_id) = group_thread_test_conn();
        let open_pr = json!({
            "number": 7, "title": "PR", "url": "https://example.invalid/pr/7",
            "baseBranch": "main", "headBranch": "feat", "state": "open", "isDraft": false
        });
        let draft_pr = json!({
            "number": 8, "title": "Draft", "url": "https://example.invalid/pr/8",
            "baseBranch": "main", "headBranch": "feat2", "state": "open", "isDraft": true
        });
        let threads: [(&str, &str, &str, Option<&str>, &str, i64, i64, Option<&str>); 10] = [
            ("coord-1", &hub_id, "Coordinator", None, "2026-01-09", 0, 0, None),
            ("t-waiting", &hub_id, "Waiting", None, "2026-01-05", 0, 0, None),
            ("t-pending", &hub_id, "Pending", None, "2026-01-04", 1, 0, None),
            ("t-errored", &hub_id, "Errored", None, "2026-01-03", 0, 0, None),
            ("t-working", &hub_id, "Working", None, "2026-01-06", 0, 0, None),
            ("t-review", &hub_id, "Review", None, "2026-01-02", 0, 0, Some("open")),
            ("t-draft", &hub_id, "Draft", None, "2026-01-01", 0, 0, Some("draft")),
            ("t-archived", &hub_id, "Archived", Some("2025-12-01"), "2026-01-07", 0, 0, None),
            ("t-resolved-task", &hub_id, "Resolved", None, "2025-12-15", 0, 0, None),
            ("t-idle", &hub_id, "Idle", None, "2025-12-31", 0, 0, None),
        ];
        for (id, project, title, archived, updated, approvals, inputs, pr) in threads {
            let pr_json = match pr {
                Some("open") => Some(open_pr.to_string()),
                Some("draft") => Some(draft_pr.to_string()),
                _ => None,
            };
            conn.execute(
                "INSERT INTO projection_threads VALUES (?1,?2,?3,?4,?5,NULL,?6,?7,?8)",
                rusqlite::params![id, project, title, archived, updated, approvals, inputs, pr_json],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO projection_threads VALUES ('t-linked',?1,'Linked',NULL,'2026-01-08',\
             NULL,0,0,?2)",
            rusqlite::params![repo_id, open_pr.to_string()],
        )
        .unwrap();

        conn.execute_batch(
            "INSERT INTO projection_thread_sessions VALUES ('t-working','running');
             INSERT INTO projection_thread_sessions VALUES ('t-errored','error');
             INSERT INTO projection_thread_sessions VALUES ('t-review','idle');
             INSERT INTO projection_thread_sessions VALUES ('t-idle','idle');
             INSERT INTO projection_turns
                 (thread_id, turn_id, state, requested_at, started_at, completed_at)
                 VALUES ('t-working','turn-1','running','2026-01-06','2026-01-06',NULL);",
        )
        .unwrap();
        for (task_id, thread_id, status, created_at) in [
            ("task-done", "t-resolved-task", "done", "2026-01-01"),
            ("task-open", "t-review", "in_progress", "2026-01-02"),
        ] {
            conn.execute(
                "INSERT INTO project_agent_tasks
                    (task_id, project_id, assigned_thread_id, status, created_at)
                 VALUES (?1,?2,?3,?4,?5)",
                rusqlite::params![task_id, hub_id, thread_id, status, created_at],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO project_agent_managed_workers VALUES (?1,'t-waiting',1)",
            [&hub_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_thread_index VALUES (?1,'t-idle',0)",
            [&hub_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_thread_index VALUES (?1,'t-linked',0)",
            [&hub_id],
        )
        .unwrap();

        let result = list_group_threads_result(&conn, &coordinator(&hub_id), &hub_id).unwrap();
        let rows = result["threads"].as_array().unwrap();
        let order: Vec<&str> = rows
            .iter()
            .map(|row| row["threadId"].as_str().unwrap())
            .collect();
        assert_eq!(
            order,
            vec![
                "t-waiting",
                "t-pending",
                "t-errored",
                "t-working",
                "t-linked",
                "t-review",
                "t-draft",
                "t-idle",
                "t-archived",
                "t-resolved-task",
            ]
        );
        assert!(
            !order.contains(&"coord-1"),
            "coordinator thread must not be listed"
        );

        let by_id = |id: &str| {
            rows.iter()
                .find(|row| row["threadId"] == json!(id))
                .unwrap()
                .clone()
        };
        let waiting = by_id("t-waiting");
        assert_eq!(waiting["state"], json!("waiting"));
        assert_eq!(waiting["stateLabel"], json!("Waiting on you"));
        assert!(waiting["taskId"].is_null());
        assert_eq!(waiting["projectTitle"], json!("Hub"));
        assert!(waiting.get("pullRequestIsDraft").is_none());

        let working = by_id("t-working");
        assert_eq!(working["state"], json!("working"));
        assert!(working["taskId"].is_null());

        let review = by_id("t-review");
        assert_eq!(review["state"], json!("review"));
        assert_eq!(review["stateLabel"], json!("Ready for review"));
        assert_eq!(review["taskId"], json!("task-open"));
        assert_eq!(review["pullRequestState"], json!("open"));
        assert_eq!(
            review["pullRequestUrl"],
            json!("https://example.invalid/pr/7")
        );
        assert_eq!(review["pullRequestIsDraft"], json!(false));

        let linked = by_id("t-linked");
        assert_eq!(linked["projectId"], json!(repo_id));
        assert_eq!(linked["projectTitle"], json!("Repo"));
        assert_eq!(linked["state"], json!("review"));

        let archived = by_id("t-archived");
        assert_eq!(archived["state"], json!("resolved"));
        assert_eq!(archived["stateLabel"], json!("Resolved"));

        let resolved_task = by_id("t-resolved-task");
        assert_eq!(resolved_task["state"], json!("resolved"));
        assert_eq!(resolved_task["taskId"], json!("task-done"));

        let draft = by_id("t-draft");
        assert_eq!(draft["state"], json!("idle"));
        assert_eq!(draft["pullRequestIsDraft"], json!(true));
    }

    #[test]
    fn parse_list_group_threads_input_rejects_missing_or_blank_project() {
        assert!(parse_list_group_threads_input(&json!({})).is_err());
        assert!(parse_list_group_threads_input(&json!({"projectId": "  "})).is_err());
        assert!(parse_list_group_threads_input(&json!({"projectId": 5})).is_err());
        assert_eq!(
            parse_list_group_threads_input(&json!({"projectId": " hub-1 "})).unwrap(),
            "hub-1"
        );
    }

    #[test]
    fn resolve_group_thread_state_matches_upstream_precedence() {
        let mut input = GroupThreadStateInput {
            archived: true,
            has_pending_approvals: true,
            ..Default::default()
        };
        assert_eq!(resolve_group_thread_state(&input), "resolved");

        input.archived = false;
        input.session_status = Some("stopped".to_string());
        assert_eq!(
            resolve_group_thread_state(&input),
            "idle",
            "a stopped session cannot answer stale pending requests"
        );

        input.has_pending_approvals = false;
        input.session_status = Some("starting".to_string());
        assert_eq!(resolve_group_thread_state(&input), "working");

        input.session_status = None;
        input.pull_request_state = Some("merged".to_string());
        assert_eq!(resolve_group_thread_state(&input), "resolved");

        input.pull_request_state = Some("open".to_string());
        input.pull_request_is_draft = Some(true);
        assert_eq!(resolve_group_thread_state(&input), "idle");

        input.pull_request_state = None;
        input.pull_request_is_draft = None;
        input.latest_turn_state = Some("error".to_string());
        input.has_latest_turn = true;
        input.latest_turn_started = true;
        input.latest_turn_completed = true;
        input.session_status = Some("running".to_string());
        assert_eq!(resolve_group_thread_state(&input), "waiting");
    }
}

#[cfg(test)]
mod context_packet_tests {
    use super::*;

    fn make_hub(conn: &Connection, hub_id: &str, coordinator_thread: &str) {
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group',?2,NULL)",
            rusqlite::params![hub_id, groups.join(hub_id).to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_configs (project_id, coordinator_thread_id) VALUES (?1,?2)",
            rusqlite::params![hub_id, coordinator_thread],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads (thread_id, project_id) VALUES (?1,?2)",
            rusqlite::params![coordinator_thread, hub_id],
        )
        .unwrap();
    }

    fn context_test_conn() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_configs (
                project_id TEXT PRIMARY KEY, coordinator_thread_id TEXT NOT NULL
            );
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT, creation_source TEXT,
                source_thread_id TEXT
            );
            CREATE TABLE project_agent_thread_index (
                project_id TEXT NOT NULL, thread_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_managed_workers (
                project_id TEXT NOT NULL, thread_id TEXT PRIMARY KEY, task_id TEXT
            );
            CREATE TABLE project_agent_goals (
                goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                acceptance_criteria TEXT, limits_json TEXT, status TEXT NOT NULL,
                continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_digests (
                project_id TEXT PRIMARY KEY, historical_coverage TEXT NOT NULL
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT NOT NULL,
                title TEXT NOT NULL, description TEXT, acceptance_criteria TEXT,
                status TEXT NOT NULL, assigned_thread_id TEXT, repair_count INTEGER NOT NULL,
                archived_at TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_task_dependencies (
                task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL, project_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_documents (
                revision_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, logical_path TEXT NOT NULL,
                revision INTEGER NOT NULL, content TEXT NOT NULL, content_hash TEXT,
                author_kind TEXT, author_thread_id TEXT, sources_json TEXT, created_at TEXT
            );",
        )
        .unwrap();

        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        make_hub(&conn, &hub_id, "coord-1");

        conn.execute(
            "INSERT INTO project_agent_goals (goal_id, project_id, objective, \
             authorization_source, scope_version, status, continuation_count, \
             worker_creation_count, authorized_at, revision, created_at, updated_at) \
             VALUES ('goal-1',?1,'Ship parity','user',1,'active',0,0, \
             '2026-01-01T00:00:00.000Z',1,'2026-01-01T00:00:00.000Z','2026-01-02T00:00:00.000Z')",
            [&hub_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_digests (project_id, historical_coverage) VALUES (?1,'partial')",
            [&hub_id],
        )
        .unwrap();
        for (path, content) in [
            ("instructions.md", "# Instructions\n\nAlways run tests.\n"),
            ("decisions.md", "# Decisions\n\n- 2026-01-01 chose Rust\n"),
            ("docs/project-bot.md", "# Custom playbook\n"),
        ] {
            conn.execute(
                "INSERT INTO project_agent_documents (revision_id, project_id, logical_path, \
                 revision, content, content_hash, author_kind, sources_json, created_at) \
                 VALUES (?1,?2,?3,1,?4,NULL,'system','[]','2026-01-01T00:00:00.000Z')",
                rusqlite::params![
                    crate::orchestration_engine::uuid_v4(),
                    hub_id,
                    path,
                    content
                ],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO project_agent_tasks (task_id, project_id, goal_id, title, status, \
             repair_count, revision, created_at, updated_at) VALUES \
             ('task-b',?1,'goal-1','Write docs','planned',0,1, \
              '2026-01-02T00:00:00.000Z','2026-01-02T00:00:00.000Z'), \
             ('task-a',?1,'goal-1','Fix bug','blocked',0,1, \
              '2026-01-01T00:00:00.000Z','2026-01-01T00:00:00.000Z'), \
             ('task-arch',?1,'goal-1','Old work','done',0,1, \
              '2026-01-05T00:00:00.000Z','2026-01-05T00:00:00.000Z')",
            [&hub_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE project_agent_tasks SET archived_at = '2026-01-05T00:00:00.000Z' \
             WHERE task_id = 'task-arch'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id) \
             VALUES ('task-b','task-a',?1)",
            [&hub_id],
        )
        .unwrap();

        (conn, hub_id)
    }

    #[test]
    fn build_context_packet_matches_upstream_shape() {
        let (conn, hub_id) = context_test_conn();
        let packet = build_context_packet(&conn, &hub_id, "coord-1").unwrap();

        assert_eq!(packet["projectId"], json!(hub_id));
        assert_eq!(packet["goal"]["id"], json!("goal-1"));
        assert_eq!(packet["goal"]["objective"], json!("Ship parity"));
        assert_eq!(
            packet["instructions"],
            json!("# Instructions\n\nAlways run tests.\n")
        );
        assert_eq!(
            packet["relevantDecisions"],
            json!("# Decisions\n\n- 2026-01-01 chose Rust\n")
        );
        assert_eq!(
            packet["documentReferences"],
            json!([
                "instructions.md",
                "decisions.md",
                "overview.md",
                "docs/project-bot.md"
            ])
        );
        assert_eq!(packet["historicalCoverage"], json!("partial"));

        // Archived tasks are excluded and live tasks follow created_at DESC.
        let tasks = packet["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0]["id"], json!("task-b"));
        assert_eq!(tasks[0]["status"], json!("planned"));
        assert_eq!(tasks[0]["dependsOnTaskIds"], json!(["task-a"]));
        assert_eq!(tasks[1]["id"], json!("task-a"));

        // The packet response is the structured contract, not a raw blob.
        assert!(packet.get("packet").is_none());
        assert!(packet.get("playbook").is_none());
        let character_count = packet["characterCount"].as_u64().unwrap();
        assert!(character_count > 0);
        assert!(character_count <= 32_000);
    }

    #[test]
    fn build_context_packet_defaults_for_empty_hub() {
        let (conn, _) = context_test_conn();
        let empty_hub = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        make_hub(&conn, &empty_hub, "coord-2");

        let packet = build_context_packet(&conn, &empty_hub, "coord-2").unwrap();
        assert_eq!(packet["projectId"], json!(empty_hub));
        assert!(packet["goal"].is_null());
        assert_eq!(packet["instructions"], json!(""));
        assert_eq!(packet["relevantDecisions"], json!(""));
        assert_eq!(packet["tasks"], json!([]));
        assert_eq!(packet["historicalCoverage"], json!("none"));
        let character_count = packet["characterCount"].as_u64().unwrap();
        assert!(character_count > 0);
        assert!(character_count <= 32_000);
    }

    #[test]
    fn build_context_packet_enforces_access_and_configuration() {
        let (conn, hub_id) = context_test_conn();
        let other_hub = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        make_hub(&conn, &other_hub, "coord-other");

        assert_eq!(
            build_context_packet(&conn, &hub_id, "coord-other")
                .unwrap_err()
                .0,
            "This thread cannot access another project's coordinator."
        );
        assert_eq!(
            build_context_packet(&conn, &hub_id, "missing-thread")
                .unwrap_err()
                .0,
            "Thread was not found."
        );

        // A hub member whose hub has no coordinator config is rejected.
        let unconfigured = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group',?2,NULL)",
            rusqlite::params![unconfigured, groups.join(&unconfigured).to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projection_threads (thread_id, project_id) VALUES ('member-3',?1)",
            [&unconfigured],
        )
        .unwrap();
        assert_eq!(
            build_context_packet(&conn, &unconfigured, "member-3")
                .unwrap_err()
                .0,
            "Project Coordinator is not configured."
        );
    }

    #[test]
    fn truncate_to_context_budget_matches_shared_rules() {
        let short = vec![("Goal".to_string(), "Ship parity".to_string())];
        let (packet, count) = truncate_to_context_budget(&short, 32_000);
        assert_eq!(packet, "## Goal\nShip parity");
        assert_eq!(count, utf16_len(&packet));

        let long = vec![("Goal".to_string(), "x".repeat(200))];
        let (packet, count) = truncate_to_context_budget(&long, 40);
        assert!(packet.ends_with("\n\n[truncated]"));
        assert_eq!(count, 40);
        assert!(utf16_len(&packet) <= 40);

        // Multi-byte content never splits a char boundary; the count can land
        // just under budget when the last whole char would overflow it.
        let emoji = vec![("Notes".to_string(), "🙂".repeat(100))];
        let (packet, count) = truncate_to_context_budget(&emoji, 33);
        assert!(packet.ends_with("\n\n[truncated]"));
        assert!(count <= 33);
        assert_eq!(count, utf16_len(&packet));
        assert!(packet.is_char_boundary(packet.len()));
    }
}

#[cfg(test)]
mod create_task_tests {
    use super::*;

    fn create_task_test_conn() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE project_agent_goals (
                goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                acceptance_criteria TEXT, limits_json TEXT, status TEXT NOT NULL,
                continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT NOT NULL,
                title TEXT NOT NULL, description TEXT, acceptance_criteria TEXT,
                status TEXT NOT NULL, assigned_thread_id TEXT, repair_count INTEGER NOT NULL,
                archived_at TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_task_dependencies (
                task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL, project_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_activity (
                activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_receipts (
                request_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, operation TEXT NOT NULL,
                result_json TEXT NOT NULL, created_at TEXT NOT NULL
            );",
        )
        .unwrap();
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let hub_root = groups.join(&hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
            rusqlite::params![hub_id, hub_root.to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_goals
                (goal_id, project_id, objective, authorization_source, scope_version,
                 limits_json, status, continuation_count, worker_creation_count,
                 authorized_at, revision, created_at, updated_at)
             VALUES ('goal-1', ?1, 'Ship parity', 'user', 1, '{}', 'active', 0, 0,
                     '2026-01-01T00:00:00.000Z', 1,
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            [&hub_id],
        )
        .unwrap();
        (conn, hub_id)
    }

    fn create_input(project_id: &str, request_id: &str, title: &str) -> CreateTaskInput {
        CreateTaskInput {
            request_id: request_id.to_string(),
            project_id: project_id.to_string(),
            goal_id: "goal-1".to_string(),
            title: title.to_string(),
            description: None,
            acceptance_criteria: None,
            depends_on_task_ids: Vec::new(),
        }
    }

    fn user_principal() -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: String::new(),
            task_id: None,
        }
    }

    fn coordinator_principal(project_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "coordinator".to_string(),
            project_id: project_id.to_string(),
            task_id: None,
        }
    }

    fn insert_task(conn: &Connection, id: &str, project_id: &str, status: &str) {
        conn.execute(
            "INSERT INTO project_agent_tasks
                (task_id, project_id, goal_id, title, status, repair_count, revision,
                 created_at, updated_at)
             VALUES (?1, ?2, 'goal-1', ?3, ?4, 0, 1,
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![id, project_id, id, status],
        )
        .unwrap();
    }

    fn error_of(result: Result<Value, WsErr>) -> (String, Option<&'static str>) {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(WsErr(message, code)) => (message, code),
        }
    }

    #[test]
    fn parse_create_task_input_matches_contract_validation() {
        let parsed = parse_create_task_input(&json!({
            "requestId": " req-1 ",
            "projectId": " hub-1 ",
            "goalId": " goal-1 ",
            "title": " Build it ",
            "description": "",
            "acceptanceCriteria": "criteria",
            "dependsOnTaskIds": [" task-a ", "task-b"]
        }))
        .unwrap();
        assert_eq!(parsed.request_id, "req-1");
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.goal_id, "goal-1");
        assert_eq!(parsed.title, "Build it");
        assert_eq!(parsed.description.as_deref(), Some(""));
        assert_eq!(parsed.acceptance_criteria.as_deref(), Some("criteria"));
        assert_eq!(parsed.depends_on_task_ids, vec!["task-a", "task-b"]);
    }

    #[test]
    fn create_task_shape_activity_and_receipt() {
        let (conn, hub_id) = create_task_test_conn();
        let input = CreateTaskInput {
            request_id: "req-create".to_string(),
            project_id: hub_id.clone(),
            goal_id: "goal-1".to_string(),
            title: "Build parity".to_string(),
            description: Some("Details".to_string()),
            acceptance_criteria: Some("Pass tests".to_string()),
            depends_on_task_ids: Vec::new(),
        };
        let task = create_task_with_principal(&conn, &input, &user_principal(), None).unwrap();
        assert_eq!(task["projectId"], json!(hub_id));
        assert_eq!(task["goalId"], json!("goal-1"));
        assert_eq!(task["title"], json!("Build parity"));
        assert_eq!(task["description"], json!("Details"));
        assert_eq!(task["acceptanceCriteria"], json!("Pass tests"));
        assert_eq!(task["status"], json!("ready"));
        assert_eq!(task["dependsOnTaskIds"], json!([]));
        assert_eq!(task["assignedThreadId"], json!(null));
        assert_eq!(task["repairCount"], json!(0));
        assert_eq!(task["archivedAt"], json!(null));
        assert_eq!(task["revision"], json!(1));
        assert_eq!(task["createdAt"], task["updatedAt"]);

        let task_id = task["id"].as_str().unwrap();
        let stored = get_task(&conn, task_id).unwrap().unwrap();
        assert_eq!(stored, task);

        let activity = conn
            .query_row(
                "SELECT kind, actor_kind, actor_thread_id, goal_id, task_id, summary \
                 FROM project_agent_activity WHERE project_id = ?1",
                [&hub_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(activity.0, "task-created");
        assert_eq!(activity.1, "user");
        assert_eq!(activity.2, None);
        assert_eq!(activity.3.as_deref(), Some("goal-1"));
        assert_eq!(activity.4.as_deref(), Some(task_id));
        assert_eq!(activity.5, "Created task: Build parity");

        let receipt = conn
            .query_row(
                "SELECT project_id, operation, result_json FROM project_agent_receipts WHERE request_id = ?1",
                ["req-create"],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .unwrap();
        assert_eq!(receipt.0, hub_id);
        assert_eq!(receipt.1, "createTask");
        let stored_task: Value = serde_json::from_str(&receipt.2).unwrap();
        assert_eq!(stored_task, task);
    }

    #[test]
    fn create_task_replays_request_id_and_rejects_workers_first() {
        let (conn, hub_id) = create_task_test_conn();
        let input = create_input(&hub_id, "req-replay", "First title");
        let first = create_task_with_principal(&conn, &input, &user_principal(), None).unwrap();

        conn.execute(
            "UPDATE project_agent_goals SET status = 'paused' WHERE goal_id = 'goal-1'",
            [],
        )
        .unwrap();

        let mut altered = input.clone();
        altered.title = "Changed title".to_string();
        let replay = create_task_with_principal(&conn, &altered, &user_principal(), None).unwrap();
        assert_eq!(replay, first);

        let worker = ProjectAgentThreadPrincipal {
            kind: "worker".to_string(),
            project_id: hub_id.clone(),
            task_id: None,
        };
        assert_eq!(
            error_of(create_task_with_principal(
                &conn,
                &input,
                &worker,
                Some("worker-thread")
            )),
            (
                "Workers cannot create tasks.".to_string(),
                Some("forbidden")
            )
        );

        let tasks: i64 = conn
            .query_row("SELECT COUNT(*) FROM project_agent_tasks", [], |r| r.get(0))
            .unwrap();
        let activity: i64 = conn
            .query_row("SELECT COUNT(*) FROM project_agent_activity", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tasks, 1);
        assert_eq!(activity, 1);
    }

    #[test]
    fn create_task_enforces_goal_rules() {
        let (conn, hub_id) = create_task_test_conn();

        let mut missing = create_input(&hub_id, "req-missing-goal", "Missing goal");
        missing.goal_id = "goal-missing".to_string();
        assert_eq!(
            error_of(create_task_with_principal(&conn, &missing, &user_principal(), None)),
            ("Goal was not found.".to_string(), Some("not-found"))
        );

        conn.execute(
            "UPDATE project_agent_goals SET project_id = 'other-hub' WHERE goal_id = 'goal-1'",
            [],
        )
        .unwrap();
        let wrong_project = create_input(&hub_id, "req-wrong-goal", "Wrong project");
        assert_eq!(
            error_of(create_task_with_principal(&conn, &wrong_project, &user_principal(), None)),
            ("Goal does not belong to this project.".to_string(), Some("forbidden"))
        );

        conn.execute(
            "UPDATE project_agent_goals SET project_id = ?1, status = 'paused' WHERE goal_id = 'goal-1'",
            [&hub_id],
        )
        .unwrap();
        let paused = create_input(&hub_id, "req-paused-goal", "Paused goal");
        assert_eq!(
            error_of(create_task_with_principal(&conn, &paused, &user_principal(), None)),
            ("Tasks can only be created for an active goal.".to_string(), Some("invalid"))
        );
    }

    #[test]
    fn create_task_enforces_access_and_principal_rules() {
        let (conn, hub_id) = create_task_test_conn();
        let input = create_input(&hub_id, "req-access", "Access");
        let worker = ProjectAgentThreadPrincipal {
            kind: "worker".to_string(),
            project_id: hub_id.clone(),
            task_id: None,
        };
        assert_eq!(
            error_of(create_task_with_principal(&conn, &input, &worker, Some("w1"))),
            ("Workers cannot create tasks.".to_string(), Some("forbidden"))
        );
    }

    #[test]
    fn create_task_rejects_member_and_cross_project_principal() {
        let (conn, hub_id) = create_task_test_conn();
        let input = create_input(&hub_id, "req-access-2", "Access 2");

        for kind in ["group-member", "unmanaged"] {
            let principal = ProjectAgentThreadPrincipal {
                kind: kind.to_string(),
                project_id: hub_id.clone(),
                task_id: None,
            };
            assert_eq!(
                error_of(create_task_with_principal(
                    &conn,
                    &input,
                    &principal,
                    Some("t1")
                )),
                ("Workers cannot create tasks.".to_string(), Some("forbidden"))
            );
        }

        let other = coordinator_principal("other-hub");
        assert_eq!(
            error_of(create_task_with_principal(
                &conn,
                &input,
                &other,
                Some("coord-other")
            )),
            (
                "This thread cannot access another project's coordinator.".to_string(),
                Some("forbidden")
            )
        );
    }

    #[test]
    fn create_task_dependency_status_rules() {
        let (conn, hub_id) = create_task_test_conn();
        insert_task(&conn, "dep-done", &hub_id, "done");
        insert_task(&conn, "dep-planned", &hub_id, "planned");

        let mut planned = create_input(&hub_id, "req-planned-dependency", "Dependent");
        planned.depends_on_task_ids = vec!["dep-done".to_string(), "dep-planned".to_string()];
        let task = create_task_with_principal(&conn, &planned, &user_principal(), None).unwrap();
        assert_eq!(task["status"], json!("planned"));
        assert_eq!(task["dependsOnTaskIds"], json!(["dep-done", "dep-planned"]));

        let mut stmt = conn
            .prepare("SELECT depends_on_task_id FROM project_agent_task_dependencies WHERE task_id = ?1 ORDER BY rowid")
            .unwrap();
        let task_id = task["id"].as_str().unwrap();
        let deps: Vec<String> = stmt
            .query_map([task_id], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(deps, vec!["dep-done", "dep-planned"]);

        let mut ready = create_input(&hub_id, "req-ready-dependency", "Ready");
        ready.depends_on_task_ids = vec!["dep-done".to_string()];
        let task = create_task_with_principal(&conn, &ready, &user_principal(), None).unwrap();
        assert_eq!(task["status"], json!("ready"));
    }

    #[test]
    fn create_task_rejects_foreign_or_missing_dependency() {
        let (conn, hub_id) = create_task_test_conn();
        insert_task(&conn, "foreign-task", "other-hub", "done");
        for dependency_id in ["missing-task", "foreign-task"] {
            let mut input = create_input(&hub_id, "req-bad-dep", "Bad dep");
            input.depends_on_task_ids = vec![dependency_id.to_string()];
            assert_eq!(
                error_of(create_task_with_principal(&conn, &input, &user_principal(), None)),
                (
                    "Task dependencies must belong to the same project.".to_string(),
                    Some("invalid")
                )
            );
        }
    }

    #[test]
    fn create_task_rejects_dependency_cycles_from_existing_edges() {
        let (conn, hub_id) = create_task_test_conn();
        conn.execute(
            "INSERT INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id) VALUES
             ('cycle-a', 'cycle-b', ?1),
             ('cycle-b', 'cycle-a', ?1)",
            [&hub_id],
        )
        .unwrap();
        let mut input = create_input(&hub_id, "req-cycle", "Cycle");
        input.depends_on_task_ids = vec!["cycle-a".to_string()];
        assert_eq!(
            error_of(create_task_with_principal(&conn, &input, &user_principal(), None)),
            (
                "Task dependencies cannot form a cycle.".to_string(),
                Some("cycle")
            )
        );
    }

    #[test]
    fn parse_create_task_input_rejects_invalid_payloads() {
        assert!(parse_create_task_input(&json!({"projectId": "hub-1", "goalId": "g", "title": "T"})).is_err());
    }
}

#[cfg(test)]
mod update_task_tests {
    use super::*;

    fn update_test_conn() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT NOT NULL,
                title TEXT NOT NULL, description TEXT, acceptance_criteria TEXT,
                status TEXT NOT NULL, assigned_thread_id TEXT, repair_count INTEGER NOT NULL,
                archived_at TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_task_dependencies (
                task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL, project_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_activity (
                activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_receipts (
                request_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, operation TEXT NOT NULL,
                result_json TEXT NOT NULL, created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_evidence (
                task_id TEXT NOT NULL
            );",
        )
        .unwrap();
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let hub_root = groups.join(&hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
            rusqlite::params![hub_id, hub_root.to_string_lossy()],
        )
        .unwrap();
        (conn, hub_id)
    }

    fn insert_task(conn: &Connection, id: &str, project_id: &str, status: &str) {
        conn.execute(
            "INSERT INTO project_agent_tasks
                (task_id, project_id, goal_id, title, description, acceptance_criteria,
                 status, repair_count, revision, created_at, updated_at)
             VALUES (?1, ?2, 'goal-1', ?3, 'old description', NULL, ?4, 0, 1,
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![id, project_id, format!("Task {id}"), status],
        )
        .unwrap();
    }

    fn insert_dependency(conn: &Connection, task_id: &str, dep_id: &str, project_id: &str) {
        conn.execute(
            "INSERT INTO project_agent_task_dependencies (task_id, depends_on_task_id, project_id) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![task_id, dep_id, project_id],
        )
        .unwrap();
    }

    fn insert_evidence(conn: &Connection, task_id: &str) {
        conn.execute(
            "INSERT INTO project_agent_evidence (task_id) VALUES (?1)",
            [task_id],
        )
        .unwrap();
    }

    fn update_input(project_id: &str, task_id: &str, request_id: &str) -> UpdateTaskInput {
        UpdateTaskInput {
            request_id: request_id.to_string(),
            project_id: project_id.to_string(),
            task_id: task_id.to_string(),
            expected_revision: 1,
            title: None,
            description: None,
            acceptance_criteria: None,
            status: None,
            depends_on_task_ids: None,
            archived: None,
            accept: None,
        }
    }

    fn user_principal() -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: String::new(),
            task_id: None,
        }
    }

    fn coordinator_principal(project_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "coordinator".to_string(),
            project_id: project_id.to_string(),
            task_id: None,
        }
    }

    fn worker_principal(project_id: &str, task_id: Option<&str>) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "worker".to_string(),
            project_id: project_id.to_string(),
            task_id: task_id.map(str::to_string),
        }
    }

    fn error_of(result: Result<Value, WsErr>) -> (String, Option<&'static str>) {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(WsErr(message, code)) => (message, code),
        }
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn parse_update_task_input_matches_contract_validation() {
        let parsed = parse_update_task_input(&json!({
            "requestId": " req-1 ",
            "projectId": " hub-1 ",
            "taskId": " task-1 ",
            "expectedRevision": 3,
            "title": " New title ",
            "description": null,
            "acceptanceCriteria": " criteria ",
            "status": "running",
            "dependsOnTaskIds": [" dep-a ", "dep-b"],
            "archived": true,
            "accept": false
        }))
        .unwrap();
        assert_eq!(parsed.request_id, "req-1");
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.task_id, "task-1");
        assert_eq!(parsed.expected_revision, 3);
        assert_eq!(parsed.title.as_deref(), Some("New title"));
        assert_eq!(parsed.description, Some(None));
        assert_eq!(parsed.acceptance_criteria, Some(Some(" criteria ".to_string())));
        assert_eq!(parsed.status.as_deref(), Some("running"));
        assert_eq!(
            parsed.depends_on_task_ids,
            Some(vec!["dep-a".to_string(), "dep-b".to_string()])
        );
        assert_eq!(parsed.archived, Some(true));
        assert_eq!(parsed.accept, Some(false));

        let minimal = parse_update_task_input(&json!({
            "requestId": "req-2",
            "projectId": "hub-1",
            "taskId": "task-1",
            "expectedRevision": 0,
            "description": ""
        }))
        .unwrap();
        assert_eq!(minimal.title, None);
        assert_eq!(minimal.description, Some(Some(String::new())));
        assert_eq!(minimal.acceptance_criteria, None);
        assert_eq!(minimal.status, None);
        assert_eq!(minimal.depends_on_task_ids, None);
        assert_eq!(minimal.archived, None);
        assert_eq!(minimal.accept, None);
    }

    #[test]
    fn parse_update_task_input_rejects_invalid_payloads() {
        let base = json!({
            "requestId": "req-1",
            "projectId": "hub-1",
            "taskId": "task-1",
            "expectedRevision": 1
        });
        let mut missing_request = base.clone();
        missing_request.as_object_mut().unwrap().remove("requestId");
        assert!(parse_update_task_input(&missing_request).is_err());

        let mut missing_task = base.clone();
        missing_task.as_object_mut().unwrap().remove("taskId");
        assert!(parse_update_task_input(&missing_task).is_err());

        let mut missing_revision = base.clone();
        missing_revision.as_object_mut().unwrap().remove("expectedRevision");
        assert!(parse_update_task_input(&missing_revision).is_err());

        let invalid_cases = vec![
            json!({"expectedRevision": -1}),
            json!({"expectedRevision": 1.5}),
            json!({"expectedRevision": "1"}),
            json!({"title": "   "}),
            json!({"title": "x".repeat(241)}),
            json!({"title": null}),
            json!({"description": 5}),
            json!({"description": "x".repeat(16_001)}),
            json!({"acceptanceCriteria": false}),
            json!({"status": "bogus"}),
            json!({"dependsOnTaskIds": "task-a"}),
            json!({"dependsOnTaskIds": [1]}),
            json!({"dependsOnTaskIds": ["  "]}),
            json!({"archived": "yes"}),
            json!({"accept": 1}),
        ];
        for patch in invalid_cases {
            let mut payload = base.clone();
            let object = payload.as_object_mut().unwrap();
            for (key, value) in patch.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
            assert!(
                parse_update_task_input(&payload).is_err(),
                "expected rejection for {patch}"
            );
        }
    }

    #[test]
    fn update_task_shape_activity_and_receipt() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "task-1", &hub_id, "ready");
        insert_task(&conn, "dep-1", &hub_id, "done");
        let input = UpdateTaskInput {
            request_id: "req-update".to_string(),
            project_id: hub_id.clone(),
            task_id: "task-1".to_string(),
            expected_revision: 1,
            title: Some("New title".to_string()),
            description: Some(None),
            acceptance_criteria: Some(Some("criteria".to_string())),
            status: Some("running".to_string()),
            depends_on_task_ids: Some(vec!["dep-1".to_string()]),
            archived: None,
            accept: None,
        };
        let updated = update_task_with_principal(&conn, &input, &user_principal(), None).unwrap();
        assert_eq!(updated["id"], json!("task-1"));
        assert_eq!(updated["title"], json!("New title"));
        assert_eq!(updated["description"], json!(null));
        assert_eq!(updated["acceptanceCriteria"], json!("criteria"));
        assert_eq!(updated["status"], json!("running"));
        assert_eq!(updated["dependsOnTaskIds"], json!(["dep-1"]));
        assert_eq!(updated["archivedAt"], json!(null));
        assert_eq!(updated["revision"], json!(2));
        assert_eq!(updated["createdAt"], json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(
            get_task(&conn, "task-1").unwrap().unwrap(),
            updated
        );
        let mut stmt = conn
            .prepare(
                "SELECT depends_on_task_id FROM project_agent_task_dependencies \
                 WHERE task_id = 'task-1'",
            )
            .unwrap();
        let deps: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(deps, vec!["dep-1"]);

        let activity = conn
            .query_row(
                "SELECT kind, actor_kind, actor_thread_id, goal_id, task_id, summary, created_at \
                 FROM project_agent_activity WHERE project_id = ?1",
                [&hub_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(activity.0, "task-updated");
        assert_eq!(activity.1, "user");
        assert_eq!(activity.2, None);
        assert_eq!(activity.3.as_deref(), Some("goal-1"));
        assert_eq!(activity.4.as_deref(), Some("task-1"));
        assert_eq!(activity.5, "Updated task: New title");
        assert_eq!(activity.6, updated["updatedAt"].as_str().unwrap());

        let receipt = conn
            .query_row(
                "SELECT project_id, operation, result_json FROM project_agent_receipts \
                 WHERE request_id = 'req-update'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(receipt.0, hub_id);
        assert_eq!(receipt.1, "updateTask");
        let stored: Value = serde_json::from_str(&receipt.2).unwrap();
        assert_eq!(stored, updated);
    }

    #[test]
    fn update_task_replays_request_id_after_access_check() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "task-1", &hub_id, "ready");
        let mut first_input = update_input(&hub_id, "task-1", "req-replay");
        first_input.title = Some("First title".to_string());
        let first = update_task_with_principal(&conn, &first_input, &user_principal(), None).unwrap();

        let mut replay_input = first_input.clone();
        replay_input.title = Some("Changed title".to_string());
        replay_input.expected_revision = 99;
        let replay = update_task_with_principal(&conn, &replay_input, &user_principal(), None).unwrap();
        assert_eq!(replay, first);
        assert_eq!(get_task(&conn, "task-1").unwrap().unwrap()["title"], json!("First title"));
        assert_eq!(count_rows(&conn, "project_agent_activity"), 1);

        let foreign = coordinator_principal("other-hub");
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &replay_input,
                &foreign,
                Some("coord-other")
            )),
            (
                "This thread cannot access another project's coordinator.".to_string(),
                Some("forbidden")
            )
        );
    }

    #[test]
    fn update_task_revision_conflict_leaves_task_and_dependencies_untouched() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "task-1", &hub_id, "ready");
        insert_task(&conn, "dep-1", &hub_id, "done");
        insert_dependency(&conn, "task-1", "dep-1", &hub_id);

        for expected in [0, 2] {
            let mut input = update_input(&hub_id, "task-1", &format!("req-conflict-{expected}"));
            input.expected_revision = expected;
            input.title = Some("Changed".to_string());
            input.depends_on_task_ids = Some(Vec::new());
            assert_eq!(
                error_of(update_task_with_principal(
                    &conn,
                    &input,
                    &user_principal(),
                    None
                )),
                (
                    "This project record changed. Reload and retry with the latest revision."
                        .to_string(),
                    Some("conflict")
                )
            );
        }
        let stored = get_task(&conn, "task-1").unwrap().unwrap();
        assert_eq!(stored["title"], json!("Task task-1"));
        assert_eq!(stored["revision"], json!(1));
        assert_eq!(stored["dependsOnTaskIds"], json!(["dep-1"]));
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);
    }

    #[test]
    fn update_task_enforces_principal_rules_and_actor_attribution() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "task-1", &hub_id, "ready");
        insert_evidence(&conn, "task-1");

        let other_worker = worker_principal(&hub_id, Some("task-other"));
        let input = update_input(&hub_id, "task-1", "req-other-worker");
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &input,
                &other_worker,
                Some("worker-other")
            )),
            (
                "A worker can only update the task it was assigned.".to_string(),
                Some("forbidden")
            )
        );

        let own_worker = worker_principal(&hub_id, Some("task-1"));
        let mut worker_input = update_input(&hub_id, "task-1", "req-worker-own");
        worker_input.status = Some("running".to_string());
        let updated =
            update_task_with_principal(&conn, &worker_input, &own_worker, Some("worker-1")).unwrap();
        assert_eq!(updated["status"], json!("running"));
        let activity = conn
            .query_row(
                "SELECT actor_kind, actor_thread_id FROM project_agent_activity \
                 WHERE project_id = ?1 ORDER BY sequence DESC LIMIT 1",
                [&hub_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .unwrap();
        assert_eq!(activity.0, "worker");
        assert_eq!(activity.1.as_deref(), Some("worker-1"));

        let mut done_input = update_input(&hub_id, "task-1", "req-worker-done");
        done_input.expected_revision = 2;
        done_input.status = Some("done".to_string());
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &done_input,
                &own_worker,
                Some("worker-1")
            )),
            (
                "A finished provider turn updates an attempt. It cannot mark a task done."
                    .to_string(),
                Some("forbidden")
            )
        );

        let member = ProjectAgentThreadPrincipal {
            kind: "group-member".to_string(),
            project_id: hub_id.clone(),
            task_id: None,
        };
        let mut accept_input = update_input(&hub_id, "task-1", "req-member-accept");
        accept_input.expected_revision = 2;
        accept_input.accept = Some(true);
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &accept_input,
                &member,
                Some("member-1")
            )),
            (
                "A worker cannot mark a task accepted. Acceptance requires the coordinator or user."
                    .to_string(),
                Some("forbidden")
            )
        );

        let coordinator = coordinator_principal(&hub_id);
        let accepted = update_task_with_principal(
            &conn,
            &accept_input,
            &coordinator,
            Some("coord-1"),
        )
        .unwrap();
        assert_eq!(accepted["status"], json!("done"));
        assert_eq!(accepted["revision"], json!(3));
        let activity = conn
            .query_row(
                "SELECT kind, actor_kind, actor_thread_id, summary FROM project_agent_activity \
                 WHERE project_id = ?1 ORDER BY sequence DESC LIMIT 1",
                [&hub_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(activity.0, "task-accepted");
        assert_eq!(activity.1, "coordinator");
        assert_eq!(activity.2.as_deref(), Some("coord-1"));
        assert_eq!(activity.3, "Accepted task: Task task-1");

        let other_coordinator = coordinator_principal("other-hub");
        let cross_input = update_input(&hub_id, "task-1", "req-cross-coord");
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &cross_input,
                &other_coordinator,
                Some("coord-other")
            )),
            (
                "This thread cannot access another project's coordinator.".to_string(),
                Some("forbidden")
            )
        );
    }

    #[test]
    fn update_task_done_requires_evidence_and_unblocks_dependents() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "task-1", &hub_id, "ready");
        insert_task(&conn, "dep-open", &hub_id, "planned");
        insert_task(&conn, "dep-planned", &hub_id, "planned");
        insert_task(&conn, "dep-blocked", &hub_id, "blocked");
        insert_task(&conn, "dep-archived", &hub_id, "planned");
        insert_task(&conn, "dep-blocked-open", &hub_id, "planned");
        insert_dependency(&conn, "dep-planned", "task-1", &hub_id);
        insert_dependency(&conn, "dep-blocked", "task-1", &hub_id);
        insert_dependency(&conn, "dep-archived", "task-1", &hub_id);
        insert_dependency(&conn, "dep-blocked-open", "task-1", &hub_id);
        insert_dependency(&conn, "dep-blocked-open", "dep-open", &hub_id);
        conn.execute(
            "UPDATE project_agent_tasks SET archived_at = '2026-01-02T00:00:00.000Z' \
             WHERE task_id = 'dep-archived'",
            [],
        )
        .unwrap();

        let mut no_evidence = update_input(&hub_id, "task-1", "req-no-evidence");
        no_evidence.status = Some("done".to_string());
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &no_evidence,
                &user_principal(),
                None
            )),
            (
                "Acceptance requires recorded evidence.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(
            get_task(&conn, "task-1").unwrap().unwrap()["status"],
            json!("ready")
        );

        let mut not_reviewable = update_input(&hub_id, "dep-open", "req-not-reviewable");
        not_reviewable.accept = Some(true);
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &not_reviewable,
                &user_principal(),
                None
            )),
            (
                "Only reviewed work can be accepted against recorded evidence.".to_string(),
                Some("invalid")
            )
        );

        insert_evidence(&conn, "task-1");
        let mut accept = update_input(&hub_id, "task-1", "req-accept");
        accept.status = Some("done".to_string());
        let accepted =
            update_task_with_principal(&conn, &accept, &user_principal(), None).unwrap();
        assert_eq!(accepted["status"], json!("done"));
        assert_eq!(accepted["revision"], json!(2));

        let planned = get_task(&conn, "dep-planned").unwrap().unwrap();
        assert_eq!(planned["status"], json!("ready"));
        assert_eq!(planned["revision"], json!(2));
        assert_eq!(planned["dependsOnTaskIds"], json!(["task-1"]));

        let blocked = get_task(&conn, "dep-blocked").unwrap().unwrap();
        assert_eq!(blocked["status"], json!("ready"));
        assert_eq!(blocked["revision"], json!(2));

        let still_blocked = get_task(&conn, "dep-blocked-open").unwrap().unwrap();
        assert_eq!(still_blocked["status"], json!("planned"));
        assert_eq!(still_blocked["revision"], json!(1));

        let archived = get_task(&conn, "dep-archived").unwrap().unwrap();
        assert_eq!(archived["status"], json!("planned"));
        assert_eq!(archived["revision"], json!(1));

        assert_eq!(count_rows(&conn, "project_agent_activity"), 1);
    }

    #[test]
    fn update_task_validates_and_preserves_dependencies() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "task-1", &hub_id, "ready");
        insert_task(&conn, "dep-1", &hub_id, "done");
        insert_task(&conn, "foreign-task", "other-hub", "done");
        insert_dependency(&conn, "task-1", "dep-1", &hub_id);

        for dependency_id in ["missing-task", "foreign-task"] {
            let mut input = update_input(&hub_id, "task-1", "req-bad-dep");
            input.depends_on_task_ids = Some(vec![dependency_id.to_string()]);
            assert_eq!(
                error_of(update_task_with_principal(
                    &conn,
                    &input,
                    &user_principal(),
                    None
                )),
                (
                    "Task dependencies must belong to the same project.".to_string(),
                    Some("invalid")
                )
            );
        }

        insert_task(&conn, "cycle-b", &hub_id, "planned");
        insert_dependency(&conn, "cycle-b", "task-1", &hub_id);
        let mut cyclic = update_input(&hub_id, "task-1", "req-cycle");
        cyclic.depends_on_task_ids = Some(vec!["cycle-b".to_string()]);
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &cyclic,
                &user_principal(),
                None
            )),
            (
                "Task dependencies cannot form a cycle.".to_string(),
                Some("cycle")
            )
        );

        let mut title_only = update_input(&hub_id, "task-1", "req-preserve-deps");
        title_only.title = Some("Renamed".to_string());
        let updated =
            update_task_with_principal(&conn, &title_only, &user_principal(), None).unwrap();
        assert_eq!(updated["dependsOnTaskIds"], json!(["dep-1"]));
    }

    #[test]
    fn update_task_reports_missing_cross_project_and_archive_transitions() {
        let (conn, hub_id) = update_test_conn();
        insert_task(&conn, "foreign-task", "other-hub", "ready");
        insert_task(&conn, "task-1", &hub_id, "ready");

        let missing = update_input(&hub_id, "missing-task", "req-missing");
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &missing,
                &user_principal(),
                None
            )),
            ("Task was not found.".to_string(), Some("not-found"))
        );

        let foreign = update_input(&hub_id, "foreign-task", "req-foreign");
        assert_eq!(
            error_of(update_task_with_principal(
                &conn,
                &foreign,
                &user_principal(),
                None
            )),
            (
                "Task does not belong to this project.".to_string(),
                Some("forbidden")
            )
        );

        let mut archive = update_input(&hub_id, "task-1", "req-archive");
        archive.archived = Some(true);
        let archived =
            update_task_with_principal(&conn, &archive, &user_principal(), None).unwrap();
        let archived_at = archived["archivedAt"].as_str().unwrap().to_string();
        assert!(!archived_at.is_empty());
        assert_eq!(archived["revision"], json!(2));

        let mut archive_again = archive.clone();
        archive_again.request_id = "req-archive-again".to_string();
        archive_again.expected_revision = 2;
        let kept =
            update_task_with_principal(&conn, &archive_again, &user_principal(), None).unwrap();
        assert_eq!(kept["archivedAt"], json!(archived_at));
        assert_eq!(kept["revision"], json!(3));

        let mut unarchive = archive.clone();
        unarchive.request_id = "req-unarchive".to_string();
        unarchive.expected_revision = 3;
        unarchive.archived = Some(false);
        let restored =
            update_task_with_principal(&conn, &unarchive, &user_principal(), None).unwrap();
        assert_eq!(restored["archivedAt"], json!(null));
        assert_eq!(restored["revision"], json!(4));
    }
}

#[cfg(test)]
mod update_goal_tests {
    use super::*;

    fn update_goal_test_conn() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE project_agent_goals (
                goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                acceptance_criteria TEXT, limits_json TEXT NOT NULL, status TEXT NOT NULL,
                continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_activity (
                activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_receipts (
                request_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, operation TEXT NOT NULL,
                result_json TEXT NOT NULL, created_at TEXT NOT NULL
            );",
        )
        .unwrap();
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let hub_root = groups.join(&hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
            rusqlite::params![hub_id, hub_root.to_string_lossy()],
        )
        .unwrap();
        (conn, hub_id)
    }

    fn insert_goal(conn: &Connection, id: &str, project_id: &str, status: &str) {
        conn.execute(
            "INSERT INTO project_agent_goals
                (goal_id, project_id, objective, authorization_source, scope_version,
                 acceptance_criteria, limits_json, status, continuation_count,
                 worker_creation_count, authorized_at, revision, created_at, updated_at)
             VALUES (?1, ?2, 'Old objective', 'user', 1, 'Old criteria',
                     '{\"maxConcurrentWorkers\":8}', ?3, 0, 0,
                     '2026-01-01T00:00:00.000Z', 1,
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![id, project_id, status],
        )
        .unwrap();
    }

    fn user_principal() -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: String::new(),
            task_id: None,
        }
    }

    fn non_user_principal(kind: &str, project_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: kind.to_string(),
            project_id: project_id.to_string(),
            task_id: None,
        }
    }

    fn update_goal_input(project_id: &str, goal_id: &str, request_id: &str) -> UpdateGoalInput {
        UpdateGoalInput {
            request_id: request_id.to_string(),
            project_id: project_id.to_string(),
            goal_id: goal_id.to_string(),
            expected_revision: 1,
            objective: None,
            acceptance_criteria: None,
            scope_version: None,
        }
    }

    fn error_of(result: Result<Value, WsErr>) -> (String, Option<&'static str>) {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(WsErr(message, code)) => (message, code),
        }
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn parse_update_goal_input_matches_contract_validation() {
        let parsed = parse_update_goal_input(&json!({
            "requestId": " req-1 ",
            "projectId": " hub-1 ",
            "goalId": " goal-1 ",
            "expectedRevision": 3,
            "objective": " Refined objective ",
            "acceptanceCriteria": null,
            "scopeVersion": 2
        }))
        .unwrap();
        assert_eq!(parsed.request_id, "req-1");
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.goal_id, "goal-1");
        assert_eq!(parsed.expected_revision, 3);
        assert_eq!(parsed.objective.as_deref(), Some("Refined objective"));
        assert_eq!(parsed.acceptance_criteria, Some(None));
        assert_eq!(parsed.scope_version, Some(2));

        let minimal = parse_update_goal_input(&json!({
            "requestId": "req-2",
            "projectId": "hub-1",
            "goalId": "goal-1",
            "expectedRevision": 0
        }))
        .unwrap();
        assert_eq!(minimal.objective, None);
        assert_eq!(minimal.acceptance_criteria, None);
        assert_eq!(minimal.scope_version, None);

        let criteria = parse_update_goal_input(&json!({
            "requestId": "req-3",
            "projectId": "hub-1",
            "goalId": "goal-1",
            "expectedRevision": 1,
            "acceptanceCriteria": " criteria "
        }))
        .unwrap();
        assert_eq!(
            criteria.acceptance_criteria,
            Some(Some(" criteria ".to_string()))
        );
    }

    #[test]
    fn parse_update_goal_input_rejects_invalid_payloads() {
        let base = json!({
            "requestId": "req-1",
            "projectId": "hub-1",
            "goalId": "goal-1",
            "expectedRevision": 1
        });
        for key in ["requestId", "projectId", "goalId", "expectedRevision"] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                parse_update_goal_input(&missing).is_err(),
                "expected missing {key} rejection"
            );
        }
        let invalid_cases = vec![
            json!({"requestId": "   "}),
            json!({"requestId": "x".repeat(257)}),
            json!({"projectId": "   "}),
            json!({"goalId": "   "}),
            json!({"expectedRevision": -1}),
            json!({"expectedRevision": 1.5}),
            json!({"expectedRevision": "1"}),
            json!({"expectedRevision": null}),
            json!({"objective": "   "}),
            json!({"objective": "x".repeat(16_001)}),
            json!({"objective": null}),
            json!({"objective": 5}),
            json!({"acceptanceCriteria": 5}),
            json!({"acceptanceCriteria": "x".repeat(16_001)}),
            json!({"acceptanceCriteria": false}),
            json!({"scopeVersion": 0}),
            json!({"scopeVersion": -1}),
            json!({"scopeVersion": 1.5}),
            json!({"scopeVersion": "1"}),
            json!({"scopeVersion": null}),
        ];
        for patch in invalid_cases {
            let mut payload = base.clone();
            let object = payload.as_object_mut().unwrap();
            for (key, value) in patch.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
            assert!(
                parse_update_goal_input(&payload).is_err(),
                "expected rejection for {patch}"
            );
        }
    }

    #[test]
    fn update_goal_shape_activity_and_receipt() {
        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        let input = UpdateGoalInput {
            request_id: "req-goal-update".to_string(),
            project_id: hub_id.clone(),
            goal_id: "goal-1".to_string(),
            expected_revision: 1,
            objective: Some("New objective".to_string()),
            acceptance_criteria: Some(Some("New criteria".to_string())),
            scope_version: Some(3),
        };
        let updated = update_goal_with_principal(&conn, &input, &user_principal()).unwrap();
        assert_eq!(updated["id"], json!("goal-1"));
        assert_eq!(updated["projectId"], json!(hub_id));
        assert_eq!(updated["objective"], json!("New objective"));
        assert_eq!(updated["authorizationSource"], json!("user"));
        assert_eq!(updated["scopeVersion"], json!(3));
        assert_eq!(updated["acceptanceCriteria"], json!("New criteria"));
        assert_eq!(
            updated["limits"],
            json!({"maxConcurrentWorkers": 8})
        );
        assert_eq!(updated["status"], json!("active"));
        assert_eq!(updated["continuationCount"], json!(0));
        assert_eq!(updated["workerCreationCount"], json!(0));
        assert_eq!(
            updated["authorizedAt"],
            json!("2026-01-01T00:00:00.000Z")
        );
        assert_eq!(updated["revision"], json!(2));
        assert_eq!(updated["createdAt"], json!("2026-01-01T00:00:00.000Z"));
        assert_ne!(updated["updatedAt"], json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(get_goal(&conn, "goal-1").unwrap().unwrap(), updated);

        let activity = conn
            .query_row(
                "SELECT kind, actor_kind, actor_thread_id, goal_id, task_id, source_json, \
                 summary, created_at FROM project_agent_activity WHERE project_id = ?1",
                [&hub_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(activity.0, "goal-updated");
        assert_eq!(activity.1, "user");
        assert_eq!(activity.2, None);
        assert_eq!(activity.3.as_deref(), Some("goal-1"));
        assert_eq!(activity.4, None);
        assert_eq!(activity.5.as_deref(), Some("null"));
        assert_eq!(activity.6, "Updated authorized goal scope.");
        assert_eq!(activity.7, updated["updatedAt"].as_str().unwrap());

        let receipt = conn
            .query_row(
                "SELECT project_id, operation, result_json FROM project_agent_receipts \
                 WHERE request_id = 'req-goal-update'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(receipt.0, hub_id);
        assert_eq!(receipt.1, "updateGoal");
        let stored: Value = serde_json::from_str(&receipt.2).unwrap();
        assert_eq!(stored, updated);

        let mut clear = input.clone();
        clear.request_id = "req-goal-clear".to_string();
        clear.expected_revision = 2;
        clear.objective = None;
        clear.acceptance_criteria = Some(None);
        clear.scope_version = None;
        let cleared = update_goal_with_principal(&conn, &clear, &user_principal()).unwrap();
        assert_eq!(cleared["objective"], json!("New objective"));
        assert_eq!(cleared["acceptanceCriteria"], json!(null));
        assert_eq!(cleared["scopeVersion"], json!(3));
        assert_eq!(cleared["revision"], json!(3));

        insert_goal(&conn, "paused-goal", &hub_id, "paused");
        let paused_input = UpdateGoalInput {
            request_id: "req-paused".to_string(),
            project_id: hub_id.clone(),
            goal_id: "paused-goal".to_string(),
            expected_revision: 1,
            objective: Some("Paused objective".to_string()),
            acceptance_criteria: None,
            scope_version: None,
        };
        let paused = update_goal_with_principal(&conn, &paused_input, &user_principal()).unwrap();
        assert_eq!(paused["status"], json!("paused"));
        assert_eq!(paused["objective"], json!("Paused objective"));
    }

    #[test]
    fn update_goal_enforces_principal_then_replays_receipt_before_access() {
        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        let mut first_input = update_goal_input(&hub_id, "goal-1", "req-replay");
        first_input.objective = Some("First objective".to_string());
        let first = update_goal_with_principal(&conn, &first_input, &user_principal()).unwrap();

        let mut replay_input = first_input.clone();
        replay_input.objective = Some("Changed objective".to_string());
        replay_input.expected_revision = 99;
        let replay = update_goal_with_principal(&conn, &replay_input, &user_principal()).unwrap();
        assert_eq!(replay, first);
        assert_eq!(
            get_goal(&conn, "goal-1").unwrap().unwrap()["objective"],
            json!("First objective")
        );
        assert_eq!(count_rows(&conn, "project_agent_activity"), 1);

        for kind in ["coordinator", "worker", "group-member", "unmanaged"] {
            let principal = non_user_principal(kind, &hub_id);
            assert_eq!(
                error_of(update_goal_with_principal(
                    &conn,
                    &replay_input,
                    &principal
                )),
                (
                    "Changing authorized goal scope is a user action.".to_string(),
                    Some("forbidden")
                ),
                "expected rejection for {kind}"
            );
        }

        conn.execute("DELETE FROM projection_projects", []).unwrap();
        assert_eq!(
            update_goal_with_principal(&conn, &replay_input, &user_principal()).unwrap(),
            first
        );
        assert_eq!(count_rows(&conn, "project_agent_activity"), 1);
    }

    #[test]
    fn update_goal_revision_conflict_leaves_goal_activity_and_receipts_untouched() {
        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        for expected in [0, 2] {
            let mut input = update_goal_input(&hub_id, "goal-1", &format!("req-conflict-{expected}"));
            input.expected_revision = expected;
            input.objective = Some("Changed".to_string());
            assert_eq!(
                error_of(update_goal_with_principal(
                    &conn,
                    &input,
                    &user_principal()
                )),
                (
                    "This project record changed. Reload and retry with the latest revision."
                        .to_string(),
                    Some("conflict")
                )
            );
        }
        let stored = get_goal(&conn, "goal-1").unwrap().unwrap();
        assert_eq!(stored["objective"], json!("Old objective"));
        assert_eq!(stored["revision"], json!(1));
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);
    }

    #[test]
    fn update_goal_reports_missing_cross_project_and_non_hub_errors() {
        let (conn, hub_id) = update_goal_test_conn();

        let missing = update_goal_input(&hub_id, "missing-goal", "req-missing");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &missing,
                &user_principal()
            )),
            ("Goal was not found.".to_string(), Some("not-found"))
        );

        insert_goal(&conn, "foreign-goal", "other-hub", "active");
        let foreign = update_goal_input(&hub_id, "foreign-goal", "req-foreign");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &foreign,
                &user_principal()
            )),
            (
                "Goal does not belong to this project.".to_string(),
                Some("forbidden")
            )
        );

        let ordinary = "ordinary-project".to_string();
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'project','Ordinary',?2,NULL)",
            rusqlite::params![ordinary, std::env::temp_dir().to_string_lossy()],
        )
        .unwrap();
        insert_goal(&conn, "ordinary-goal", &ordinary, "active");
        let non_hub = update_goal_input(&ordinary, "ordinary-goal", "req-non-hub");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &non_hub,
                &user_principal()
            )),
            (
                "The coordinator is only available on hubs.".to_string(),
                Some("forbidden")
            )
        );

        let missing_project = update_goal_input("no-such-hub", "goal-1", "req-no-hub");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &missing_project,
                &user_principal()
            )),
            (
                "Project \"no-such-hub\" was not found.".to_string(),
                Some("not-found")
            )
        );
        let forbidden_first = update_goal_input("no-such-hub", "goal-1", "req-forbidden-first");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &forbidden_first,
                &non_user_principal("coordinator", &hub_id)
            )),
            (
                "Changing authorized goal scope is a user action.".to_string(),
                Some("forbidden")
            )
        );
    }

    #[test]
    fn update_goal_reports_activity_and_receipt_persist_failures() {
        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        conn.execute("DROP TABLE project_agent_activity", []).unwrap();
        let input = update_goal_input(&hub_id, "goal-1", "req-activity-fail");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &input,
                &user_principal()
            )),
            (
                "Failed to record project activity.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);

        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        conn.execute_batch(
            "CREATE TRIGGER fail_receipt_insert BEFORE INSERT ON project_agent_receipts
             BEGIN SELECT RAISE(ABORT, 'receipt insert failed'); END;",
        )
        .unwrap();
        let input = update_goal_input(&hub_id, "goal-1", "req-receipt-fail");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &input,
                &user_principal()
            )),
            (
                "Failed to persist request receipt.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_activity"), 1);

        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        conn.execute("DROP TABLE project_agent_receipts", []).unwrap();
        let input = update_goal_input(&hub_id, "goal-1", "req-receipt-load-fail");
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &input,
                &user_principal()
            )),
            (
                "Failed to load request receipt.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
    }

    #[test]
    fn update_goal_remains_user_only_while_coordinator_can_pause_goal() {
        let (conn, hub_id) = update_goal_test_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        let coordinator = non_user_principal("coordinator", &hub_id);
        assert_eq!(
            error_of(update_goal_with_principal(
                &conn,
                &update_goal_input(&hub_id, "goal-1", "req-update-coordinator"),
                &coordinator
            )),
            (
                "Changing authorized goal scope is a user action.".to_string(),
                Some("forbidden")
            )
        );
        let control = GoalControlInput {
            project_id: hub_id.clone(),
            goal_id: "goal-1".to_string(),
            expected_revision: 1,
        };
        let paused = update_goal_status_with_principal(
            &conn,
            &control,
            "paused",
            "goal-paused",
            "Paused the project goal. Current tasks may settle.",
            &coordinator,
            Some("coordinator-thread"),
        )
        .unwrap();
        assert_eq!(paused["status"], json!("paused"));
        assert_eq!(paused["revision"], json!(2));
        assert_eq!(paused["objective"], json!("Old objective"));
        assert_eq!(
            get_goal(&conn, "goal-1").unwrap().unwrap()["status"],
            json!("paused")
        );
    }
}

#[cfg(test)]
mod start_goal_tests {
    use super::*;

    fn start_goal_test_conn() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE project_agent_configs (
                project_id TEXT PRIMARY KEY,
                limits_json TEXT
            );
            CREATE TABLE project_agent_goals (
                goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                acceptance_criteria TEXT, limits_json TEXT NOT NULL, status TEXT NOT NULL,
                continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_activity (
                activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_receipts (
                request_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, operation TEXT NOT NULL,
                result_json TEXT NOT NULL, created_at TEXT NOT NULL
            );",
        )
        .unwrap();
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let hub_root = groups.join(&hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
            rusqlite::params![hub_id, hub_root.to_string_lossy()],
        )
        .unwrap();
        (conn, hub_id)
    }

    fn insert_config_limits(conn: &Connection, project_id: &str, limits_json: Option<&str>) {
        conn.execute(
            "INSERT INTO project_agent_configs (project_id, limits_json) VALUES (?1, ?2)",
            rusqlite::params![project_id, limits_json],
        )
        .unwrap();
    }

    fn insert_goal_status(conn: &Connection, id: &str, project_id: &str, status: &str) {
        conn.execute(
            "INSERT INTO project_agent_goals
                (goal_id, project_id, objective, authorization_source, scope_version,
                 acceptance_criteria, limits_json, status, continuation_count,
                 worker_creation_count, authorized_at, revision, created_at, updated_at)
             VALUES (?1, ?2, 'Old objective', 'user', 1, NULL,
                     '{\"maxConcurrentWorkers\":8,\"maxNewWorkersPerTurn\":8,
                     \"maxWorkerCreationsPerGoal\":40,\"maxAutomaticContinuationsPerGoal\":20,
                     \"maxRepairRoundsPerTask\":2}', ?3, 0, 0,
                     '2026-01-01T00:00:00.000Z', 1,
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![id, project_id, status],
        )
        .unwrap();
    }

    fn user_principal() -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: String::new(),
            task_id: None,
        }
    }

    fn non_user_principal(kind: &str, project_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: kind.to_string(),
            project_id: project_id.to_string(),
            task_id: None,
        }
    }

    fn start_goal_input(project_id: &str, request_id: &str) -> StartGoalInput {
        StartGoalInput {
            request_id: request_id.to_string(),
            project_id: project_id.to_string(),
            objective: "Ship parity".to_string(),
            acceptance_criteria: None,
            limits: None,
        }
    }

    fn config_limits() -> Value {
        json!({
            "maxConcurrentWorkers": 6,
            "maxNewWorkersPerTurn": 5,
            "maxWorkerCreationsPerGoal": 30,
            "maxAutomaticContinuationsPerGoal": 12,
            "maxRepairRoundsPerTask": 3,
        })
    }

    fn input_limits() -> Value {
        json!({
            "maxConcurrentWorkers": 2,
            "maxNewWorkersPerTurn": 3,
            "maxWorkerCreationsPerGoal": 4,
            "maxAutomaticContinuationsPerGoal": 5,
            "maxRepairRoundsPerTask": 1,
        })
    }

    fn error_of(result: Result<Value, WsErr>) -> (String, Option<&'static str>) {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(WsErr(message, code)) => (message, code),
        }
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn parse_start_goal_input_matches_contract_validation() {
        let parsed = parse_start_goal_input(&json!({
            "requestId": " req-1 ",
            "projectId": " hub-1 ",
            "objective": " Ship parity ",
            "acceptanceCriteria": " criteria ",
            "limits": {
                "maxConcurrentWorkers": 2,
                "maxNewWorkersPerTurn": 3,
                "maxWorkerCreationsPerGoal": 4,
                "maxAutomaticContinuationsPerGoal": 5,
                "maxRepairRoundsPerTask": 1,
                "extra": true
            }
        }))
        .unwrap();
        assert_eq!(parsed.request_id, "req-1");
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.objective, "Ship parity");
        assert_eq!(parsed.acceptance_criteria.as_deref(), Some(" criteria "));
        assert_eq!(parsed.limits, Some(input_limits()));

        let minimal = parse_start_goal_input(&json!({
            "requestId": "req-2",
            "projectId": "hub-1",
            "objective": "   Trimmed objective   "
        }))
        .unwrap();
        assert_eq!(minimal.objective, "Trimmed objective");
        assert_eq!(minimal.acceptance_criteria, None);
        assert_eq!(minimal.limits, None);

        let padded = " ".repeat(10);
        let boundary = parse_start_goal_input(&json!({
            "requestId": "req-3",
            "projectId": "hub-1",
            "objective": format!("{padded}{}{padded}", "x".repeat(16_000)),
            "acceptanceCriteria": "y".repeat(16_000)
        }))
        .unwrap();
        assert_eq!(boundary.objective.chars().count(), 16_000);
        assert_eq!(boundary.acceptance_criteria.unwrap().chars().count(), 16_000);
    }

    #[test]
    fn parse_start_goal_input_rejects_invalid_payloads() {
        let base = json!({
            "requestId": "req-1",
            "projectId": "hub-1",
            "objective": "Ship parity"
        });
        for key in ["requestId", "projectId", "objective"] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                parse_start_goal_input(&missing).is_err(),
                "expected missing {key} rejection"
            );
        }
        let invalid = json!({
            "maxConcurrentWorkers": 1,
            "maxNewWorkersPerTurn": 1,
            "maxWorkerCreationsPerGoal": 1,
            "maxAutomaticContinuationsPerGoal": 1,
            "maxRepairRoundsPerTask": 1
        });
        let limits_with = |key: &str, value: Value| {
            let mut limits = invalid.clone();
            limits.as_object_mut().unwrap().insert(key.to_string(), value);
            limits
        };
        let mut missing_field = invalid.clone();
        missing_field.as_object_mut().unwrap().remove("maxNewWorkersPerTurn");
        let invalid_cases = vec![
            json!({"requestId": "   "}),
            json!({"requestId": "x".repeat(257)}),
            json!({"requestId": null}),
            json!({"projectId": "   "}),
            json!({"projectId": 5}),
            json!({"objective": "   "}),
            json!({"objective": "x".repeat(16_001)}),
            json!({"objective": null}),
            json!({"objective": 5}),
            json!({"acceptanceCriteria": null}),
            json!({"acceptanceCriteria": "x".repeat(16_001)}),
            json!({"acceptanceCriteria": 5}),
            json!({"acceptanceCriteria": false}),
            json!({"limits": null}),
            json!({"limits": []}),
            json!({"limits": "limits"}),
            json!({"limits": {}}),
            json!({"limits": missing_field}),
            json!({"limits": limits_with("maxConcurrentWorkers", json!(0))}),
            json!({"limits": limits_with("maxNewWorkersPerTurn", json!(-1))}),
            json!({"limits": limits_with("maxWorkerCreationsPerGoal", json!(1.5))}),
            json!({"limits": limits_with("maxAutomaticContinuationsPerGoal", json!("1"))}),
            json!({"limits": limits_with("maxRepairRoundsPerTask", Value::Null)}),
        ];
        for patch in invalid_cases {
            let mut payload = base.clone();
            let object = payload.as_object_mut().unwrap();
            for (key, value) in patch.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
            assert!(
                parse_start_goal_input(&payload).is_err(),
                "expected rejection for {patch}"
            );
        }
    }

    #[test]
    fn start_goal_creates_goal_activity_and_receipt() {
        let (conn, hub_id) = start_goal_test_conn();
        let limits = config_limits();
        insert_config_limits(&conn, &hub_id, Some(&limits.to_string()));
        let input = start_goal_input(&hub_id, "req-goal");
        let goal = start_goal_with_principal(&conn, &input, &user_principal()).unwrap();

        assert!(goal["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(goal["projectId"], json!(hub_id));
        assert_eq!(goal["objective"], json!("Ship parity"));
        assert_eq!(goal["authorizationSource"], json!("user"));
        assert_eq!(goal["scopeVersion"], json!(1));
        assert_eq!(goal["acceptanceCriteria"], json!(null));
        assert_eq!(goal["limits"], limits);
        assert_eq!(goal["status"], json!("active"));
        assert_eq!(goal["continuationCount"], json!(0));
        assert_eq!(goal["workerCreationCount"], json!(0));
        assert_eq!(goal["authorizedAt"], goal["createdAt"]);
        assert_eq!(goal["createdAt"], goal["updatedAt"]);
        assert_eq!(goal["revision"], json!(1));

        let stored = get_goal(&conn, goal["id"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!(stored, goal);

        let activity = conn
            .query_row(
                "SELECT kind, actor_kind, actor_thread_id, goal_id, task_id, source_json, \
                 summary, created_at FROM project_agent_activity WHERE project_id = ?1",
                [&hub_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(activity.0, "goal-started");
        assert_eq!(activity.1, "user");
        assert_eq!(activity.2, None);
        assert_eq!(activity.3, goal["id"].as_str().map(str::to_string));
        assert_eq!(activity.4, None);
        assert_eq!(activity.5.as_deref(), Some("null"));
        assert_eq!(activity.6, "Started goal: Ship parity");
        assert_eq!(activity.7, goal["createdAt"].as_str().unwrap());

        let receipt = conn
            .query_row(
                "SELECT project_id, operation, result_json FROM project_agent_receipts \
                 WHERE request_id = 'req-goal'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(receipt.0, hub_id);
        assert_eq!(receipt.1, "startGoal");
        assert_eq!(serde_json::from_str::<Value>(&receipt.2).unwrap(), goal);
    }

    #[test]
    fn start_goal_limits_precedence_and_acceptance_criteria() {
        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        let mut input = start_goal_input(&hub_id, "req-input-limits");
        input.acceptance_criteria = Some("  keep spacing  ".to_string());
        input.limits = Some(input_limits());
        let goal = start_goal_with_principal(&conn, &input, &user_principal()).unwrap();
        assert_eq!(goal["limits"], input_limits());
        assert_eq!(goal["acceptanceCriteria"], json!("  keep spacing  "));

        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, None);
        let goal = start_goal_with_principal(
            &conn,
            &start_goal_input(&hub_id, "req-null-config"),
            &user_principal(),
        )
        .unwrap();
        assert_eq!(goal["limits"], default_project_agent_limits());

        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some("null"));
        let goal = start_goal_with_principal(
            &conn,
            &start_goal_input(&hub_id, "req-json-null-config"),
            &user_principal(),
        )
        .unwrap();
        assert_eq!(goal["limits"], default_project_agent_limits());

        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some("{}"));
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&hub_id, "req-invalid-config"),
                &user_principal(),
            )),
            (
                "Failed to load project coordinator.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_goals"), 0);
    }

    #[test]
    fn start_goal_enforces_principal_then_replays_receipt_before_access() {
        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        let prior = json!({"id": "prior-goal", "projectId": hub_id});
        save_receipt_row(&conn, "req-replay", &hub_id, "startGoal", &prior).unwrap();
        let input = start_goal_input(&hub_id, "req-replay");

        for kind in ["coordinator", "worker", "group-member", "unmanaged"] {
            assert_eq!(
                error_of(start_goal_with_principal(
                    &conn,
                    &input,
                    &non_user_principal(kind, &hub_id),
                )),
                (
                    "Goal authorization can originate only from a user action.".to_string(),
                    Some("forbidden")
                ),
                "expected rejection for {kind}"
            );
        }

        conn.execute("DELETE FROM projection_projects", []).unwrap();
        assert_eq!(
            start_goal_with_principal(&conn, &input, &user_principal()).unwrap(),
            prior
        );
        assert_eq!(count_rows(&conn, "project_agent_goals"), 0);
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
    }

    #[test]
    fn start_goal_loads_hub_config_and_active_goal_in_order() {
        let (conn, hub_id) = start_goal_test_conn();

        let missing = "no-such-hub".to_string();
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&missing, "req-missing"),
                &user_principal(),
            )),
            (
                "Project \"no-such-hub\" was not found.".to_string(),
                Some("not-found")
            )
        );

        let ordinary = "ordinary-project".to_string();
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'project','Ordinary',?2,NULL)",
            rusqlite::params![ordinary, std::env::temp_dir().to_string_lossy()],
        )
        .unwrap();
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&ordinary, "req-ordinary"),
                &user_principal(),
            )),
            (
                "The coordinator is only available on hubs.".to_string(),
                Some("forbidden")
            )
        );

        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&hub_id, "req-unconfigured"),
                &user_principal(),
            )),
            (
                "Project Coordinator is not configured.".to_string(),
                Some("unconfigured")
            )
        );

        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        for status in ["active", "paused"] {
            let goal_id = format!("existing-{status}");
            insert_goal_status(&conn, &goal_id, &hub_id, status);
            let request_id = format!("req-conflict-{status}");
            assert_eq!(
                error_of(start_goal_with_principal(
                    &conn,
                    &start_goal_input(&hub_id, &request_id),
                    &user_principal(),
                )),
                (
                    "This project already has an active or paused goal.".to_string(),
                    Some("conflict")
                )
            );
        }
        assert_eq!(count_rows(&conn, "project_agent_goals"), 2);
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);

        conn.execute(
            "UPDATE project_agent_goals SET status = 'stopped' WHERE goal_id = 'existing-active'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE project_agent_goals SET status = 'completed' WHERE goal_id = 'existing-paused'",
            [],
        )
        .unwrap();
        let goal = start_goal_with_principal(
            &conn,
            &start_goal_input(&hub_id, "req-after-closed"),
            &user_principal(),
        )
        .unwrap();
        assert_eq!(goal["status"], json!("active"));
        assert_eq!(count_rows(&conn, "project_agent_goals"), 3);
    }

    #[test]
    fn start_goal_reports_mapped_persist_and_load_failures() {
        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        conn.execute("DROP TABLE project_agent_activity", []).unwrap();
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&hub_id, "req-activity-fail"),
                &user_principal(),
            )),
            (
                "Failed to record project activity.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_goals"), 1);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);

        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        conn.execute_batch(
            "CREATE TRIGGER fail_receipt_insert BEFORE INSERT ON project_agent_receipts
             BEGIN SELECT RAISE(ABORT, 'receipt insert failed'); END;",
        )
        .unwrap();
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&hub_id, "req-receipt-fail"),
                &user_principal(),
            )),
            (
                "Failed to persist request receipt.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_goals"), 1);
        assert_eq!(count_rows(&conn, "project_agent_activity"), 1);

        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        conn.execute_batch(
            "CREATE TRIGGER fail_goal_insert BEFORE INSERT ON project_agent_goals
             BEGIN SELECT RAISE(ABORT, 'goal insert failed'); END;",
        )
        .unwrap();
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&hub_id, "req-goal-fail"),
                &user_principal(),
            )),
            (
                "Failed to start project goal.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);

        let (conn, hub_id) = start_goal_test_conn();
        insert_config_limits(&conn, &hub_id, Some(&config_limits().to_string()));
        conn.execute("DROP TABLE project_agent_receipts", []).unwrap();
        assert_eq!(
            error_of(start_goal_with_principal(
                &conn,
                &start_goal_input(&hub_id, "req-receipt-load-fail"),
                &user_principal(),
            )),
            (
                "Failed to load request receipt.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&conn, "project_agent_goals"), 0);
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
    }
}

#[cfg(test)]
mod goal_control_tests {
    use super::*;

    fn goal_control_conn() -> (Connection, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                workspace_root TEXT, deleted_at TEXT
            );
            CREATE TABLE project_agent_configs (
                project_id TEXT PRIMARY KEY,
                coordinator_thread_id TEXT,
                coordinator_name TEXT,
                coordinator_model_selection_json TEXT,
                coordinator_provider_options_json TEXT,
                worker_routing_json TEXT,
                limits_json TEXT,
                capture_enabled INTEGER,
                enabled INTEGER,
                automation_id TEXT,
                revision INTEGER,
                created_at TEXT,
                updated_at TEXT,
                disabled_at TEXT,
                goal TEXT,
                icon TEXT,
                coordinator_icon TEXT,
                coordinator_color TEXT,
                auto_memory_enabled INTEGER,
                library_path TEXT,
                library_remote_url TEXT,
                library_push_on_change INTEGER,
                paused_at TEXT,
                archived_at TEXT,
                paused_automation_ids TEXT
            );
            CREATE TABLE project_agent_goals (
                goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                acceptance_criteria TEXT, limits_json TEXT NOT NULL, status TEXT NOT NULL,
                continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_activity (
                activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_receipts (
                request_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, operation TEXT NOT NULL,
                result_json TEXT NOT NULL, created_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT,
                title TEXT, description TEXT, acceptance_criteria TEXT, status TEXT,
                assigned_thread_id TEXT, repair_count INTEGER, archived_at TEXT,
                revision INTEGER, created_at TEXT, updated_at TEXT
            );
            CREATE TABLE project_agent_task_dependencies (
                task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL,
                project_id TEXT NOT NULL
            );",
        )
        .unwrap();
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let hub_root = groups.join(&hub_id);
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
            rusqlite::params![hub_id, hub_root.to_string_lossy()],
        )
        .unwrap();
        (conn, hub_id)
    }

    fn insert_goal(conn: &Connection, id: &str, project_id: &str, status: &str) {
        conn.execute(
            "INSERT INTO project_agent_goals
                (goal_id, project_id, objective, authorization_source, scope_version,
                 acceptance_criteria, limits_json, status, continuation_count,
                 worker_creation_count, authorized_at, revision, created_at, updated_at)
             VALUES (?1, ?2, 'Old objective', 'user', 1, 'Old criteria',
                     '{}', ?3, 0, 0, '2026-01-01T00:00:00.000Z', 1,
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![id, project_id, status],
        )
        .unwrap();
    }

    fn insert_config(conn: &Connection, project_id: &str, coordinator_thread_id: &str) {
        conn.execute(
            "INSERT INTO project_agent_configs (project_id, coordinator_thread_id, \
             coordinator_name, coordinator_model_selection_json, limits_json, capture_enabled, \
             enabled, revision, created_at, updated_at) \
             VALUES (?1, ?2, 'Coord', '{}', '{}', 0, 1, 1, '2026-01-01', '2026-01-01')",
            rusqlite::params![project_id, coordinator_thread_id],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_task(
        conn: &Connection,
        task_id: &str,
        project_id: &str,
        goal_id: &str,
        status: &str,
        assigned_thread_id: Option<&str>,
        archived_at: Option<&str>,
        created_at: &str,
    ) {
        conn.execute(
            "INSERT INTO project_agent_tasks (task_id, project_id, goal_id, title, description, \
             acceptance_criteria, status, assigned_thread_id, repair_count, archived_at, revision, \
             created_at, updated_at) VALUES (?1,?2,?3,'Task',NULL,NULL,?4,?5,0,?6,1,?7,?7)",
            rusqlite::params![
                task_id,
                project_id,
                goal_id,
                status,
                assigned_thread_id,
                archived_at,
                created_at
            ],
        )
        .unwrap();
    }

    fn control_input(project_id: &str, goal_id: &str, expected_revision: i64) -> GoalControlInput {
        GoalControlInput {
            project_id: project_id.to_string(),
            goal_id: goal_id.to_string(),
            expected_revision,
        }
    }

    fn user_principal() -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: String::new(),
            task_id: None,
        }
    }

    fn principal(kind: &str, project_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: kind.to_string(),
            project_id: project_id.to_string(),
            task_id: None,
        }
    }

    fn pause(
        conn: &Connection,
        input: &GoalControlInput,
        principal: &ProjectAgentThreadPrincipal,
        principal_thread_id: Option<&str>,
    ) -> Result<Value, WsErr> {
        update_goal_status_with_principal(
            conn,
            input,
            "paused",
            "goal-paused",
            "Paused the project goal. Current tasks may settle.",
            principal,
            principal_thread_id,
        )
    }

    fn resume(
        conn: &Connection,
        input: &GoalControlInput,
        principal: &ProjectAgentThreadPrincipal,
        principal_thread_id: Option<&str>,
    ) -> Result<Value, WsErr> {
        update_goal_status_with_principal(
            conn,
            input,
            "active",
            "goal-resumed",
            "Resumed the project goal.",
            principal,
            principal_thread_id,
        )
    }

    fn stop_with_interrupts(
        conn: &Connection,
        input: &GoalControlInput,
        principal: &ProjectAgentThreadPrincipal,
        principal_thread_id: Option<&str>,
        interrupts: &mut Vec<String>,
    ) -> Result<Value, WsErr> {
        update_goal_status_with_interrupt(
            conn,
            input,
            "stopped",
            "goal-stopped",
            "Stopped the project goal. Pending continuations were cancelled.",
            principal,
            principal_thread_id,
            |thread_id| interrupts.push(thread_id.to_string()),
        )
    }

    fn error_of(result: Result<Value, WsErr>) -> (String, Option<&'static str>) {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(WsErr(message, code)) => (message, code),
        }
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    fn activity_rows(conn: &Connection, project_id: &str) -> Vec<Value> {
        let mut stmt = conn
            .prepare(
                "SELECT kind, actor_kind, actor_thread_id, goal_id, task_id, source_json, \
                 summary, created_at FROM project_agent_activity \
                 WHERE project_id = ?1 ORDER BY sequence ASC",
            )
            .unwrap();
        let rows = stmt
            .query_map([project_id], |r| {
                Ok(json!({
                    "kind": r.get::<_, String>(0)?,
                    "actorKind": r.get::<_, String>(1)?,
                    "actorThreadId": r.get::<_, Option<String>>(2)?,
                    "goalId": r.get::<_, Option<String>>(3)?,
                    "taskId": r.get::<_, Option<String>>(4)?,
                    "source": r.get::<_, Option<String>>(5)?,
                    "summary": r.get::<_, String>(6)?,
                    "createdAt": r.get::<_, String>(7)?,
                }))
            })
            .unwrap();
        rows.map(|row| row.unwrap()).collect()
    }

    #[test]
    fn parse_goal_control_input_matches_contract_validation() {
        let parsed = parse_goal_control_input(&json!({
            "requestId": " req-1 ",
            "projectId": " hub-1 ",
            "goalId": " goal-1 ",
            "expectedRevision": 3
        }))
        .unwrap();
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.goal_id, "goal-1");
        assert_eq!(parsed.expected_revision, 3);

        let zero = parse_goal_control_input(&json!({
            "requestId": "req-2",
            "projectId": "hub-1",
            "goalId": "goal-1",
            "expectedRevision": 0
        }))
        .unwrap();
        assert_eq!(zero.expected_revision, 0);
    }

    #[test]
    fn parse_goal_control_input_rejects_invalid_payloads() {
        let base = json!({
            "requestId": "req-1",
            "projectId": "hub-1",
            "goalId": "goal-1",
            "expectedRevision": 1
        });
        for key in ["requestId", "projectId", "goalId", "expectedRevision"] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                parse_goal_control_input(&missing).is_err(),
                "expected missing {key} rejection"
            );
        }
        let invalid_cases = vec![
            json!({"requestId": "   "}),
            json!({"requestId": "x".repeat(257)}),
            json!({"requestId": 5}),
            json!({"projectId": "   "}),
            json!({"projectId": 5}),
            json!({"goalId": "   "}),
            json!({"goalId": 5}),
            json!({"expectedRevision": -1}),
            json!({"expectedRevision": 1.5}),
            json!({"expectedRevision": "1"}),
            json!({"expectedRevision": null}),
        ];
        for patch in invalid_cases {
            let mut payload = base.clone();
            let object = payload.as_object_mut().unwrap();
            for (key, value) in patch.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
            assert!(
                parse_goal_control_input(&payload).is_err(),
                "expected rejection for {patch}"
            );
        }
    }

    #[test]
    fn goal_status_transitions_record_activity_without_receipts() {
        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        insert_config(&conn, &hub_id, "coord-thread");

        let paused = pause(
            &conn,
            &control_input(&hub_id, "goal-1", 1),
            &user_principal(),
            None,
        )
        .unwrap();
        assert_eq!(paused["id"], json!("goal-1"));
        assert_eq!(paused["status"], json!("paused"));
        assert_eq!(paused["revision"], json!(2));
        assert_ne!(paused["updatedAt"], json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(get_goal(&conn, "goal-1").unwrap().unwrap(), paused);
        let activity = activity_rows(&conn, &hub_id);
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0]["kind"], json!("goal-paused"));
        assert_eq!(activity[0]["actorKind"], json!("user"));
        assert_eq!(activity[0]["actorThreadId"], json!(null));
        assert_eq!(activity[0]["goalId"], json!("goal-1"));
        assert_eq!(activity[0]["taskId"], json!(null));
        assert_eq!(activity[0]["source"], json!("null"));
        assert_eq!(
            activity[0]["summary"],
            json!("Paused the project goal. Current tasks may settle.")
        );
        assert_eq!(activity[0]["createdAt"], paused["updatedAt"]);

        let resumed = resume(
            &conn,
            &control_input(&hub_id, "goal-1", 2),
            &user_principal(),
            None,
        )
        .unwrap();
        assert_eq!(resumed["status"], json!("active"));
        assert_eq!(resumed["revision"], json!(3));
        let activity = activity_rows(&conn, &hub_id);
        assert_eq!(activity.len(), 2);
        assert_eq!(activity[1]["kind"], json!("goal-resumed"));
        assert_eq!(activity[1]["summary"], json!("Resumed the project goal."));
        assert_eq!(activity[1]["createdAt"], resumed["updatedAt"]);

        let mut interrupts = Vec::new();
        let stopped = stop_with_interrupts(
            &conn,
            &control_input(&hub_id, "goal-1", 3),
            &user_principal(),
            None,
            &mut interrupts,
        )
        .unwrap();
        assert_eq!(stopped["status"], json!("stopped"));
        assert_eq!(stopped["revision"], json!(4));
        assert_eq!(interrupts, vec!["coord-thread".to_string()]);
        let activity = activity_rows(&conn, &hub_id);
        assert_eq!(activity.len(), 3);
        assert_eq!(activity[2]["kind"], json!("goal-stopped"));
        assert_eq!(
            activity[2]["summary"],
            json!("Stopped the project goal. Pending continuations were cancelled.")
        );
        assert_eq!(activity[2]["createdAt"], stopped["updatedAt"]);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);
    }

    #[test]
    fn goal_controls_enforce_principal_and_actor_attribution() {
        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");

        for kind in ["worker", "group-member", "unmanaged"] {
            let caller = principal(kind, &hub_id);
            assert_eq!(
                error_of(pause(
                    &conn,
                    &control_input(&hub_id, "goal-1", 1),
                    &caller,
                    Some("t-1"),
                )),
                (
                    "Goal controls require the user or coordinator.".to_string(),
                    Some("forbidden")
                ),
                "expected rejection for {kind}"
            );
        }
        let foreign_coordinator = principal("coordinator", "other-hub");
        assert_eq!(
            error_of(pause(
                &conn,
                &control_input(&hub_id, "goal-1", 1),
                &foreign_coordinator,
                Some("coord-thread"),
            )),
            (
                "Goal controls require the user or coordinator.".to_string(),
                Some("forbidden")
            )
        );

        let coordinator = principal("coordinator", &hub_id);
        let paused = pause(
            &conn,
            &control_input(&hub_id, "goal-1", 1),
            &coordinator,
            Some("coord-thread"),
        )
        .unwrap();
        assert_eq!(paused["status"], json!("paused"));
        let resumed = resume(
            &conn,
            &control_input(&hub_id, "goal-1", 2),
            &coordinator,
            Some("coord-thread"),
        )
        .unwrap();
        assert_eq!(resumed["status"], json!("active"));
        let activity = activity_rows(&conn, &hub_id);
        assert_eq!(activity.len(), 2);
        for row in &activity {
            assert_eq!(row["actorKind"], json!("coordinator"));
            assert_eq!(row["actorThreadId"], json!("coord-thread"));
        }

        assert_eq!(
            error_of(update_goal_status_with_principal(
                &conn,
                &control_input(&hub_id, "goal-1", 3),
                "stopped",
                "goal-stopped",
                "Stopped the project goal. Pending continuations were cancelled.",
                &coordinator,
                Some("coord-thread"),
            )),
            (
                "Stopping a goal is a user action.".to_string(),
                Some("forbidden")
            )
        );
        assert_eq!(
            get_goal(&conn, "goal-1").unwrap().unwrap()["status"],
            json!("active")
        );

        let missing = control_input("no-such-hub", "missing-goal", 1);
        assert_eq!(
            error_of(pause(
                &conn,
                &missing,
                &principal("worker", "whatever"),
                Some("t-1"),
            )),
            (
                "Goal controls require the user or coordinator.".to_string(),
                Some("forbidden")
            )
        );
        assert_eq!(
            error_of(pause(
                &conn,
                &missing,
                &principal("coordinator", "no-such-hub"),
                Some("coord-thread"),
            )),
            (
                "Project \"no-such-hub\" was not found.".to_string(),
                Some("not-found")
            )
        );
    }

    #[test]
    fn goal_controls_report_missing_cross_project_non_hub_and_resume_stopped_errors() {
        let (conn, hub_id) = goal_control_conn();
        let caller = user_principal();

        assert_eq!(
            error_of(pause(
                &conn,
                &control_input(&hub_id, "missing-goal", 1),
                &caller,
                None,
            )),
            ("Goal was not found.".to_string(), Some("not-found"))
        );

        insert_goal(&conn, "foreign-goal", "other-hub", "active");
        assert_eq!(
            error_of(pause(
                &conn,
                &control_input(&hub_id, "foreign-goal", 1),
                &caller,
                None,
            )),
            (
                "Goal does not belong to this project.".to_string(),
                Some("forbidden")
            )
        );

        let ordinary = "ordinary-project".to_string();
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'project','Ordinary',?2,NULL)",
            rusqlite::params![ordinary, std::env::temp_dir().to_string_lossy()],
        )
        .unwrap();
        insert_goal(&conn, "ordinary-goal", &ordinary, "active");
        assert_eq!(
            error_of(pause(
                &conn,
                &control_input(&ordinary, "ordinary-goal", 1),
                &caller,
                None,
            )),
            (
                "The coordinator is only available on hubs.".to_string(),
                Some("forbidden")
            )
        );

        assert_eq!(
            error_of(pause(
                &conn,
                &control_input("no-such-hub", "goal-1", 1),
                &caller,
                None,
            )),
            (
                "Project \"no-such-hub\" was not found.".to_string(),
                Some("not-found")
            )
        );

        insert_goal(&conn, "stopped-goal", &hub_id, "stopped");
        assert_eq!(
            error_of(resume(
                &conn,
                &control_input(&hub_id, "stopped-goal", 1),
                &caller,
                None,
            )),
            (
                "A stopped goal cannot be resumed.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(
            get_goal(&conn, "stopped-goal").unwrap().unwrap()["status"],
            json!("stopped")
        );
    }

    #[test]
    fn goal_controls_revision_conflict_leaves_state_untouched() {
        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        for expected in [0, 2] {
            assert_eq!(
                error_of(pause(
                    &conn,
                    &control_input(&hub_id, "goal-1", expected),
                    &user_principal(),
                    None,
                )),
                (
                    "This project record changed. Reload and retry with the latest revision."
                        .to_string(),
                    Some("conflict")
                )
            );
        }
        let stored = get_goal(&conn, "goal-1").unwrap().unwrap();
        assert_eq!(stored["status"], json!("active"));
        assert_eq!(stored["revision"], json!(1));
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);
    }

    #[test]
    fn stop_goal_interrupts_coordinator_and_open_goal_tasks_in_order() {
        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        insert_config(&conn, &hub_id, "coord-thread");
        insert_task(
            &conn,
            "t-running",
            &hub_id,
            "goal-1",
            "running",
            Some("thread-running"),
            None,
            "2026-01-03T00:00:00.000Z",
        );
        insert_task(
            &conn,
            "t-done",
            &hub_id,
            "goal-1",
            "done",
            Some("thread-done"),
            None,
            "2026-01-05T00:00:00.000Z",
        );
        insert_task(
            &conn,
            "t-cancelled",
            &hub_id,
            "goal-1",
            "cancelled",
            Some("thread-cancelled"),
            None,
            "2026-01-04T00:00:00.000Z",
        );
        insert_task(
            &conn,
            "t-unassigned",
            &hub_id,
            "goal-1",
            "ready",
            None,
            None,
            "2026-01-06T00:00:00.000Z",
        );
        insert_task(
            &conn,
            "t-archived",
            &hub_id,
            "goal-1",
            "ready",
            Some("thread-archived"),
            Some("2026-01-02T00:00:00.000Z"),
            "2026-01-07T00:00:00.000Z",
        );
        insert_task(
            &conn,
            "t-other-goal",
            &hub_id,
            "goal-2",
            "ready",
            Some("thread-other-goal"),
            None,
            "2026-01-08T00:00:00.000Z",
        );
        insert_task(
            &conn,
            "t-blocked",
            &hub_id,
            "goal-1",
            "blocked",
            Some("thread-blocked"),
            None,
            "2026-01-01T00:00:00.000Z",
        );

        let mut interrupts = Vec::new();
        let stopped = stop_with_interrupts(
            &conn,
            &control_input(&hub_id, "goal-1", 1),
            &user_principal(),
            None,
            &mut interrupts,
        )
        .unwrap();
        assert_eq!(stopped["status"], json!("stopped"));
        assert_eq!(stopped["revision"], json!(2));
        assert_eq!(
            interrupts,
            vec![
                "coord-thread".to_string(),
                "thread-running".to_string(),
                "thread-blocked".to_string(),
            ]
        );
        let activity = activity_rows(&conn, &hub_id);
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0]["kind"], json!("goal-stopped"));
        assert_eq!(activity[0]["actorThreadId"], json!(null));
    }

    #[test]
    fn stop_goal_requires_config_after_saving_and_reports_task_list_failure() {
        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        let mut interrupts = Vec::new();
        assert_eq!(
            error_of(stop_with_interrupts(
                &conn,
                &control_input(&hub_id, "goal-1", 1),
                &user_principal(),
                None,
                &mut interrupts,
            )),
            (
                "Project Coordinator is not configured.".to_string(),
                Some("unconfigured")
            )
        );
        assert!(interrupts.is_empty());
        let stored = get_goal(&conn, "goal-1").unwrap().unwrap();
        assert_eq!(stored["status"], json!("stopped"));
        assert_eq!(stored["revision"], json!(2));
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);

        let stopped_again = stop_with_interrupts(
            &conn,
            &control_input(&hub_id, "goal-1", 2),
            &user_principal(),
            None,
            &mut interrupts,
        )
        .unwrap();
        assert_eq!(stopped_again["revision"], json!(3));
        assert!(interrupts.is_empty());
        let activity = activity_rows(&conn, &hub_id);
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0]["kind"], json!("goal-stopped"));

        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        insert_config(&conn, &hub_id, "coord-thread");
        conn.execute("DROP TABLE project_agent_configs", []).unwrap();
        let mut interrupts = Vec::new();
        assert_eq!(
            error_of(stop_with_interrupts(
                &conn,
                &control_input(&hub_id, "goal-1", 1),
                &user_principal(),
                None,
                &mut interrupts,
            )),
            (
                "Failed to load project coordinator.".to_string(),
                Some("invalid")
            )
        );
        assert!(interrupts.is_empty());
        assert_eq!(
            get_goal(&conn, "goal-1").unwrap().unwrap()["status"],
            json!("stopped")
        );

        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        insert_config(&conn, &hub_id, "coord-thread");
        conn.execute("DROP TABLE project_agent_tasks", []).unwrap();
        let mut interrupts = Vec::new();
        assert_eq!(
            error_of(stop_with_interrupts(
                &conn,
                &control_input(&hub_id, "goal-1", 1),
                &user_principal(),
                None,
                &mut interrupts,
            )),
            (
                "Failed to list managed workers.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(interrupts, vec!["coord-thread".to_string()]);
        assert_eq!(
            get_goal(&conn, "goal-1").unwrap().unwrap()["status"],
            json!("stopped")
        );
        assert_eq!(count_rows(&conn, "project_agent_activity"), 0);
    }

    #[test]
    fn goal_controls_report_activity_persist_failure() {
        let (conn, hub_id) = goal_control_conn();
        insert_goal(&conn, "goal-1", &hub_id, "active");
        conn.execute("DROP TABLE project_agent_activity", []).unwrap();
        assert_eq!(
            error_of(pause(
                &conn,
                &control_input(&hub_id, "goal-1", 1),
                &user_principal(),
                None,
            )),
            (
                "Failed to record project activity.".to_string(),
                Some("invalid")
            )
        );
        let stored = get_goal(&conn, "goal-1").unwrap().unwrap();
        assert_eq!(stored["status"], json!("paused"));
        assert_eq!(stored["revision"], json!(2));
        assert_eq!(count_rows(&conn, "project_agent_receipts"), 0);
    }
}

#[cfg(test)]
mod managed_thread_authority_tests {
    use super::*;

    fn authority_conn() -> (Connection, String, String, String) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE project_agent_configs (
                project_id TEXT PRIMARY KEY, coordinator_thread_id TEXT NOT NULL
            );
            CREATE TABLE project_agent_linked_projects (
                project_id TEXT NOT NULL, linked_project_id TEXT NOT NULL,
                PRIMARY KEY (project_id, linked_project_id)
            );
            CREATE TABLE project_agent_managed_workers (
                thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, task_id TEXT
            );
            CREATE TABLE project_agent_tasks (
                task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL,
                assigned_thread_id TEXT, updated_at TEXT NOT NULL
            );
            CREATE TABLE project_agent_thread_index (
                project_id TEXT NOT NULL, thread_id TEXT NOT NULL,
                PRIMARY KEY (project_id, thread_id)
            );
            CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, kind TEXT, workspace_root TEXT,
                deleted_at TEXT
            );
            CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT, deleted_at TEXT,
                creation_source TEXT, source_thread_id TEXT
            );",
        )
        .unwrap();
        let hub1 = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let hub2 = format!("hub-{}", crate::orchestration_engine::uuid_v4());
        let repo = format!("repo-{}", crate::orchestration_engine::uuid_v4());
        let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
        for hub in [&hub1, &hub2] {
            conn.execute(
                "INSERT INTO projection_projects VALUES (?1,'group',?2,NULL)",
                rusqlite::params![hub, groups.join(hub).to_string_lossy()],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO projection_projects VALUES (?1,'project',?2,NULL)",
            rusqlite::params![repo, std::env::temp_dir().join(&repo).to_string_lossy()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_configs VALUES (?1,'coord-1')",
            [&hub1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO project_agent_configs VALUES (?1,'coord-2')",
            [&hub2],
        )
        .unwrap();
        (conn, hub1, hub2, repo)
    }

    fn insert_thread(conn: &Connection, thread_id: &str, project_id: &str) {
        conn.execute(
            "INSERT INTO projection_threads (thread_id, project_id, deleted_at) \
             VALUES (?1, ?2, NULL)",
            rusqlite::params![thread_id, project_id],
        )
        .unwrap();
    }

    #[test]
    fn managed_thread_assertion_enforces_worker_and_cross_project_rules() {
        let (conn, hub1, hub2, repo) = authority_conn();
        insert_thread(&conn, "coord-1", &hub1);
        insert_thread(&conn, "coord-2", &hub2);
        insert_thread(&conn, "hub1-target", &hub1);
        insert_thread(&conn, "repo-unrelated", &repo);
        insert_thread(&conn, "repo-worker", &repo);
        insert_thread(&conn, "repo-other-worker", &repo);
        insert_thread(&conn, "repo-task-thread", &repo);

        // Same-project coordinator driving is allowed.
        assert!(
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "hub1-target").is_ok()
        );

        // Unlinked repositories are denied before ownership checks.
        let blocked =
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "repo-unrelated")
                .unwrap_err();
        assert_eq!(blocked.0, "Cross-project control is blocked.");
        assert_eq!(blocked.1, Some("forbidden"));

        conn.execute(
            "INSERT INTO project_agent_linked_projects VALUES (?1, ?2)",
            [&hub1, &repo],
        )
        .unwrap();
        // Linked is not enough: the target must be an owned worker or task thread.
        assert_eq!(
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "repo-unrelated")
                .unwrap_err()
                .0,
            "Cross-project control is blocked."
        );

        conn.execute(
            "INSERT INTO project_agent_managed_workers (thread_id, project_id, task_id) \
             VALUES ('repo-worker', ?1, NULL), ('repo-other-worker', ?2, NULL)",
            rusqlite::params![hub1, hub2],
        )
        .unwrap();
        assert!(assert_caller_may_drive_managed_thread(&conn, "coord-1", "repo-worker").is_ok());
        assert_eq!(
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "repo-other-worker")
                .unwrap_err()
                .0,
            "Cross-project control is blocked."
        );

        conn.execute(
            "INSERT INTO project_agent_linked_projects VALUES (?1, ?2)",
            [&hub2, &repo],
        )
        .unwrap();
        assert!(
            assert_caller_may_drive_managed_thread(&conn, "coord-2", "repo-other-worker").is_ok()
        );
        assert_eq!(
            assert_caller_may_drive_managed_thread(&conn, "coord-2", "repo-worker")
                .unwrap_err()
                .0,
            "Cross-project control is blocked."
        );

        // A task assigned to a thread in the coordinator's own project is allowed.
        conn.execute(
            "INSERT INTO project_agent_tasks (task_id, project_id, assigned_thread_id, updated_at) \
             VALUES ('task-1', ?1, 'repo-task-thread', '2026-01-01T00:00:00.000Z')",
            [&hub1],
        )
        .unwrap();
        assert!(
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "repo-task-thread").is_ok()
        );
        assert_eq!(
            assert_caller_may_drive_managed_thread(&conn, "coord-2", "repo-task-thread")
                .unwrap_err()
                .0,
            "Cross-project control is blocked."
        );

        // Unlinking revokes even previously-owned workers.
        conn.execute(
            "DELETE FROM project_agent_linked_projects WHERE project_id = ?1 AND linked_project_id = ?2",
            [&hub1, &repo],
        )
        .unwrap();
        assert_eq!(
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "repo-worker")
                .unwrap_err()
                .0,
            "Cross-project control is blocked."
        );

        let missing =
            assert_caller_may_drive_managed_thread(&conn, "coord-1", "missing-thread")
                .unwrap_err();
        assert_eq!(missing.0, "Target thread was not found.");
        assert_eq!(missing.1, Some("not-found"));
    }

    #[test]
    fn worker_callers_are_denied_before_target_lookup() {
        let (conn, hub1, _hub2, _repo) = authority_conn();
        insert_thread(&conn, "coord-1", &hub1);
        insert_thread(&conn, "worker-thread", &hub1);
        conn.execute(
            "INSERT INTO project_agent_managed_workers (thread_id, project_id, task_id) \
             VALUES ('worker-thread', ?1, NULL)",
            [&hub1],
        )
        .unwrap();

        let denied =
            assert_caller_may_drive_managed_thread(&conn, "worker-thread", "missing-thread")
                .unwrap_err();
        assert_eq!(denied.0, "Workers cannot create further workers by default.");
        assert_eq!(denied.1, Some("forbidden"));
    }

    #[test]
    fn non_managed_callers_skip_cross_project_managed_checks() {
        let (conn, hub1, _hub2, repo) = authority_conn();
        insert_thread(&conn, "plain-caller", &repo);
        insert_thread(&conn, "hub1-target", &hub1);

        assert!(
            assert_caller_may_drive_managed_thread(&conn, "plain-caller", "hub1-target").is_ok()
        );
        assert_eq!(
            assert_caller_may_drive_managed_thread(&conn, "missing-caller", "hub1-target")
                .unwrap_err()
                .0,
            "Thread was not found."
        );
    }
}

#[cfg(test)]
mod configure_tests {
    use super::*;
    use std::cell::RefCell;

    fn provider_settings() -> Value {
        json!({
            "providers": {
                "codex": {"enabled": true},
                "claudeAgent": {"enabled": true},
                "cursor": {"enabled": true},
                "devin": {"enabled": true},
                "antigravity": {"enabled": true},
                "grok": {"enabled": true},
                "droid": {"enabled": true},
                "opencode": {"enabled": true},
                "pi": {"enabled": true},
                "omp": {"enabled": true}
            }
        })
    }

    fn healthy_statuses() -> Vec<Value> {
        vec![
            json!({"provider": "codex", "available": true}),
            json!({"provider": "claudeAgent", "available": true}),
            json!({"provider": "grok", "available": true}),
        ]
    }

    fn user_principal() -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: "user".to_string(),
            project_id: String::new(),
            task_id: None,
        }
    }

    fn principal(kind: &str, project_id: &str) -> ProjectAgentThreadPrincipal {
        ProjectAgentThreadPrincipal {
            kind: kind.to_string(),
            project_id: project_id.to_string(),
            task_id: None,
        }
    }

    fn configure_payload(hub_id: &str, request_id: &str) -> Value {
        json!({
            "requestId": request_id,
            "projectId": hub_id,
            "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
        })
    }

    fn error_of(result: Result<Value, WsErr>) -> (String, Option<&'static str>) {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(WsErr(message, code)) => (message, code),
        }
    }

    fn count_rows(conn: &Connection, table: &str) -> i64 {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    struct ConfigureFixture {
        conn: Connection,
        hub_id: String,
        dispatched: RefCell<Vec<Value>>,
    }

    impl ConfigureFixture {
        fn new() -> Self {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(
                "CREATE TABLE projection_projects (
                    project_id TEXT PRIMARY KEY, kind TEXT, title TEXT,
                    workspace_root TEXT, deleted_at TEXT
                );
                CREATE TABLE project_agent_configs (
                    project_id TEXT PRIMARY KEY, coordinator_thread_id TEXT NOT NULL,
                    coordinator_name TEXT NOT NULL, coordinator_model_selection_json TEXT,
                    coordinator_provider_options_json TEXT, worker_routing_json TEXT,
                    limits_json TEXT, capture_enabled INTEGER NOT NULL, enabled INTEGER NOT NULL,
                    automation_id TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL, disabled_at TEXT, goal TEXT, icon TEXT,
                    coordinator_icon TEXT, coordinator_color TEXT,
                    auto_memory_enabled INTEGER NOT NULL, library_path TEXT,
                    library_remote_url TEXT, library_push_on_change INTEGER NOT NULL,
                    paused_at TEXT, archived_at TEXT, paused_automation_ids TEXT
                );
                CREATE TABLE project_agent_linked_projects (
                    project_id TEXT NOT NULL, linked_project_id TEXT NOT NULL, created_at TEXT,
                    PRIMARY KEY (project_id, linked_project_id)
                );
                CREATE TABLE project_agent_goals (
                    goal_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, objective TEXT NOT NULL,
                    authorization_source TEXT NOT NULL, scope_version INTEGER NOT NULL,
                    acceptance_criteria TEXT, limits_json TEXT NOT NULL, status TEXT NOT NULL,
                    continuation_count INTEGER NOT NULL, worker_creation_count INTEGER NOT NULL,
                    authorized_at TEXT NOT NULL, revision INTEGER NOT NULL,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                );
                CREATE TABLE project_agent_digests (
                    project_id TEXT PRIMARY KEY, summary TEXT NOT NULL, focus_items_json TEXT NOT NULL,
                    pinned_focus_json TEXT NOT NULL, coverage_from_sequence INTEGER NOT NULL,
                    coverage_to_sequence INTEGER NOT NULL, historical_coverage TEXT NOT NULL,
                    summarized_thread_count INTEGER NOT NULL, pending_thread_count INTEGER NOT NULL,
                    generation_state TEXT NOT NULL, generated_at TEXT, last_good_at TEXT,
                    last_error TEXT
                );
                CREATE TABLE project_agent_tasks (
                    task_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, goal_id TEXT NOT NULL,
                    title TEXT NOT NULL, description TEXT, acceptance_criteria TEXT,
                    status TEXT NOT NULL, assigned_thread_id TEXT, repair_count INTEGER NOT NULL,
                    archived_at TEXT, revision INTEGER NOT NULL, created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE project_agent_task_dependencies (
                    task_id TEXT NOT NULL, depends_on_task_id TEXT NOT NULL, project_id TEXT NOT NULL
                );
                CREATE TABLE project_agent_activity (
                    activity_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, sequence INTEGER NOT NULL,
                    kind TEXT NOT NULL, actor_kind TEXT NOT NULL, actor_thread_id TEXT,
                    goal_id TEXT, task_id TEXT, source_json TEXT, summary TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE project_agent_receipts (
                    request_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, operation TEXT NOT NULL,
                    result_json TEXT NOT NULL, created_at TEXT NOT NULL
                );
                CREATE TABLE project_agent_managed_workers (
                    project_id TEXT NOT NULL, thread_id TEXT PRIMARY KEY, batch_id TEXT,
                    request_id TEXT, title TEXT, task_id TEXT, settled_at TEXT,
                    settle_outcome TEXT, waiting_since TEXT, stuck_kind TEXT, stuck_since TEXT,
                    task_prompt TEXT, recovery_episode TEXT, recovery_step INTEGER NOT NULL,
                    nudge_at TEXT, recoveries_used INTEGER NOT NULL, needs_you INTEGER NOT NULL,
                    needs_you_at TEXT, active_turn_origin TEXT, active_turn_command_id TEXT,
                    result_summary TEXT, result_at TEXT, created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE project_agent_document_heads (
                    project_id TEXT NOT NULL, logical_path TEXT NOT NULL, revision INTEGER NOT NULL,
                    content_hash TEXT, disk_hash TEXT, conflict_pending INTEGER NOT NULL,
                    updated_at TEXT, PRIMARY KEY (project_id, logical_path)
                );
                CREATE TABLE project_agent_documents (
                    revision_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, logical_path TEXT NOT NULL,
                    revision INTEGER NOT NULL, content TEXT NOT NULL, content_hash TEXT NOT NULL,
                    author_kind TEXT NOT NULL, author_thread_id TEXT, sources_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );
                CREATE TABLE project_agent_thread_index (
                    project_id TEXT NOT NULL, thread_id TEXT NOT NULL, excluded INTEGER NOT NULL,
                    archived INTEGER NOT NULL, summary_status TEXT NOT NULL,
                    last_updated_at TEXT, last_summarized_at TEXT,
                    PRIMARY KEY (project_id, thread_id)
                );
                CREATE TABLE project_agent_work_items (
                    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                    work_item_id TEXT NOT NULL UNIQUE, project_id TEXT NOT NULL,
                    scope_key TEXT NOT NULL, task_index INTEGER NOT NULL, state TEXT NOT NULL,
                    worker_thread_id TEXT, slot_held INTEGER NOT NULL DEFAULT 0,
                    revision INTEGER NOT NULL, record_json TEXT NOT NULL,
                    UNIQUE (project_id, scope_key, task_index)
                );
                CREATE TABLE projection_threads (
                    thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, created_at TEXT,
                    deleted_at TEXT, archived_at TEXT, pending_approval_count INTEGER,
                    pending_user_input_count INTEGER, latest_turn_id TEXT
                );
                CREATE TABLE projection_thread_sessions (thread_id TEXT PRIMARY KEY, status TEXT);
                CREATE TABLE projection_turns (
                    turn_id TEXT PRIMARY KEY, thread_id TEXT, state TEXT, started_at TEXT,
                    completed_at TEXT, requested_at TEXT
                );
                CREATE TABLE projection_messages (
                    message_id TEXT PRIMARY KEY, role TEXT, text TEXT, created_at TEXT,
                    updated_at TEXT
                );
                CREATE TABLE automation_definitions (
                    automation_id TEXT PRIMARY KEY, project_id TEXT, source_thread_id TEXT,
                    name TEXT, prompt TEXT, schedule_json TEXT, enabled INTEGER,
                    next_run_at TEXT, model_selection_json TEXT, runtime_mode TEXT,
                    interaction_mode TEXT, worktree_mode TEXT, mode TEXT, target_thread_id TEXT,
                    stop_on_error INTEGER, minimum_interval_seconds INTEGER,
                    max_runtime_seconds INTEGER, retry_policy_json TEXT, misfire_policy TEXT,
                    acknowledged_risks_json TEXT, iteration_count INTEGER NOT NULL DEFAULT 0,
                    max_iterations INTEGER, consecutive_failure_count INTEGER NOT NULL DEFAULT 0,
                    heartbeat_cooldown_seconds INTEGER NOT NULL DEFAULT 60,
                    proposal_state TEXT, disabled_reason TEXT, disabled_at TEXT,
                    created_at TEXT, updated_at TEXT, managed_by_project INTEGER,
                    archived_at TEXT
                );
                CREATE TABLE automation_runs (
                    run_id TEXT PRIMARY KEY, automation_id TEXT NOT NULL,
                    project_id TEXT NOT NULL, thread_id TEXT, turn_id TEXT,
                    trigger_type TEXT NOT NULL, status TEXT NOT NULL,
                    scheduled_for TEXT NOT NULL, deferred_until TEXT, claimed_by TEXT,
                    claimed_at TEXT, lease_expires_at TEXT, started_at TEXT,
                    finished_at TEXT, thread_create_command_id TEXT,
                    turn_start_command_id TEXT, message_id TEXT, error TEXT,
                    result_json TEXT, permission_snapshot_json TEXT NOT NULL,
                    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
                );",
            )
            .unwrap();
            let (_, _, _, groups) = crate::server_lifecycle::canonical_workspace_roots();
            let hub_id = format!("hub-{}", crate::orchestration_engine::uuid_v4());
            let hub_root = groups.join(&hub_id);
            conn.execute(
                "INSERT INTO projection_projects VALUES (?1,'group','Hub',?2,NULL)",
                rusqlite::params![hub_id, hub_root.to_string_lossy()],
            )
            .unwrap();
            Self {
                conn,
                hub_id,
                dispatched: RefCell::new(Vec::new()),
            }
        }

        fn run(&self, payload: &Value, principal: &ProjectAgentThreadPrincipal) -> Result<Value, WsErr> {
            self.run_with(payload, principal, &provider_settings(), &healthy_statuses())
        }

        fn run_with(
            &self,
            payload: &Value,
            principal: &ProjectAgentThreadPrincipal,
            settings: &Value,
            statuses: &[Value],
        ) -> Result<Value, WsErr> {
            let input = parse_configure_service_input(payload)?;
            let dispatch = |command: &Value| -> Result<Value, WsErr> {
                self.dispatched.borrow_mut().push(command.clone());
                Ok(json!({}))
            };
            configure_with_principal_and_effects(
                &self.conn,
                &input,
                principal,
                settings,
                statuses,
                &dispatch,
            )
        }

        fn commands(&self) -> Vec<Value> {
            self.dispatched.borrow().clone()
        }

        fn clear_commands(&self) {
            self.dispatched.borrow_mut().clear();
        }

        fn config_row(&self) -> Vec<Option<String>> {
            config_row(&self.conn, &self.hub_id).unwrap().unwrap()
        }
    }

    impl Drop for ConfigureFixture {
        fn drop(&mut self) {
            let mirror = PathBuf::from(state_dir())
                .join("project-context")
                .join(&self.hub_id);
            let _ = std::fs::remove_dir_all(mirror);
        }
    }

    fn insert_projection_thread(
        conn: &Connection,
        thread_id: &str,
        project_id: &str,
        title: &str,
        created_at: &str,
    ) {
        conn.execute(
            "INSERT INTO projection_threads (thread_id, project_id, title, created_at) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![thread_id, project_id, title, created_at],
        )
        .unwrap();
    }

    fn insert_heartbeat_automation(
        conn: &Connection,
        automation_id: &str,
        project_id: &str,
        source_thread_id: &str,
        schedule: &Value,
        prompt: &str,
    ) {
        conn.execute(
            "INSERT INTO automation_definitions \
             (automation_id, project_id, source_thread_id, name, prompt, schedule_json, enabled, \
              model_selection_json, runtime_mode, interaction_mode, worktree_mode, mode, \
              target_thread_id, stop_on_error, minimum_interval_seconds, max_runtime_seconds, \
              retry_policy_json, misfire_policy, acknowledged_risks_json, iteration_count, \
              created_at, updated_at, managed_by_project) \
             VALUES (?1,?2,?3,'events',?4,?5,1,?6,'approval-required','default','auto',\
              'heartbeat',?3,1,60,3600,'{\"type\":\"none\"}','coalesce','[]',0,?7,?7,1)",
            rusqlite::params![
                automation_id,
                project_id,
                source_thread_id,
                prompt,
                schedule.to_string(),
                json!({"provider": "codex", "model": "gpt-6-astra"}).to_string(),
                "2026-01-01T00:00:00.000Z",
            ],
        )
        .unwrap();
    }

    fn insert_managed_worker(conn: &Connection, project_id: &str, thread_id: &str) {
        conn.execute(
            "INSERT INTO project_agent_managed_workers \
             (project_id, thread_id, recovery_step, recoveries_used, needs_you, created_at, updated_at) \
             VALUES (?1, ?2, 0, 0, 0, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![project_id, thread_id],
        )
        .unwrap();
    }

    fn insert_assigned_task(
        conn: &Connection,
        task_id: &str,
        project_id: &str,
        thread_id: &str,
        archived: bool,
    ) {
        conn.execute(
            "INSERT INTO project_agent_tasks \
             (task_id, project_id, goal_id, title, status, assigned_thread_id, repair_count, \
              archived_at, revision, created_at, updated_at) \
             VALUES (?1, ?2, 'goal-1', 'Task', 'running', ?3, 0, ?4, 1, \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            rusqlite::params![
                task_id,
                project_id,
                thread_id,
                if archived {
                    Some("2026-01-02T00:00:00.000Z")
                } else {
                    None
                }
            ],
        )
        .unwrap();
    }

    #[test]
    fn parse_configure_input_matches_contract_validation() {
        let parsed = parse_configure_input(&json!({
            "requestId": " req-1 ",
            "projectId": " hub-1 ",
            "coordinatorName": " Astra Bot ",
            "coordinatorModelSelection": {"provider": "codex", "model": " gpt-6-astra "},
            "coordinatorProviderOptions": {"codex": {"binaryPath": "/bin/codex"}, "extra": 1},
            "workerRouting": {
                "modelSelection": {"provider": "claudeAgent", "model": " claude-sonnet-5 "},
                "providerOptions": {"claudeAgent": {"permissionMode": "default"}},
                "environment": "worktree",
                "runtimeMode": "full-access",
                "extra": true
            },
            "limits": {
                "maxConcurrentWorkers": 2,
                "maxNewWorkersPerTurn": 3,
                "maxWorkerCreationsPerGoal": 4,
                "maxAutomaticContinuationsPerGoal": 5,
                "maxRepairRoundsPerTask": 1,
                "extra": true
            },
            "captureEnabled": false,
            "expectedRevision": 2,
            "importedInstructions": "  keep spacing  ",
            "goal": " Ship hubs ",
            "icon": " folder ",
            "coordinatorIcon": null,
            "coordinatorColor": " #ff0000 ",
            "autoMemoryEnabled": true,
            "userDisplayName": " Dilip ",
            "greeting": " Welcome ",
            "libraryPath": " /custom/library ",
            "libraryRemoteUrl": " https://example.com/library.git ",
            "libraryPushOnChange": true
        }))
        .unwrap();
        assert_eq!(parsed.request_id, "req-1");
        assert_eq!(parsed.project_id, "hub-1");
        assert_eq!(parsed.coordinator_name.as_deref(), Some("Astra Bot"));
        assert_eq!(
            parsed.coordinator_model_selection,
            json!({"provider": "codex", "instanceId": "codex", "model": "gpt-6-astra"})
        );
        let provider_options = parsed.coordinator_provider_options.unwrap();
        assert_eq!(provider_options["codex"]["binaryPath"], json!("/bin/codex"));
        assert!(provider_options.get("extra").is_none());
        let routing = parsed.worker_routing.unwrap();
        assert_eq!(
            routing,
            json!({
                "modelSelection": {
                    "provider": "claudeAgent",
                    "instanceId": "claudeAgent",
                    "model": "claude-sonnet-5"
                },
                "providerOptions": {"claudeAgent": {"permissionMode": "default"}},
                "environment": "worktree",
                "runtimeMode": "full-access"
            })
        );
        assert_eq!(parsed.limits, Some(json!({
            "maxConcurrentWorkers": 2,
            "maxNewWorkersPerTurn": 3,
            "maxWorkerCreationsPerGoal": 4,
            "maxAutomaticContinuationsPerGoal": 5,
            "maxRepairRoundsPerTask": 1
        })));
        assert_eq!(parsed.capture_enabled, Some(false));
        assert_eq!(parsed.expected_revision, Some(2));
        assert_eq!(parsed.imported_instructions.as_deref(), Some("  keep spacing  "));
        assert_eq!(parsed.goal.as_deref(), Some(" Ship hubs "));
        assert_eq!(parsed.icon, Some(Some("folder".to_string())));
        assert_eq!(parsed.coordinator_icon, Some(None));
        assert_eq!(parsed.coordinator_color, Some(Some("#ff0000".to_string())));
        assert_eq!(parsed.auto_memory_enabled, Some(true));
        assert_eq!(parsed.user_display_name.as_deref(), Some("Dilip"));
        assert_eq!(parsed.greeting.as_deref(), Some("Welcome"));
        assert_eq!(parsed.library_path, Some(Some("/custom/library".to_string())));
        assert_eq!(
            parsed.library_remote_url,
            Some(Some("https://example.com/library.git".to_string()))
        );
        assert_eq!(parsed.library_push_on_change, Some(true));

        let minimal_payload = json!({
            "requestId": "req-2",
            "projectId": "hub-1",
            "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"}
        });
        let minimal = parse_configure_input(&minimal_payload).unwrap();
        assert_eq!(minimal.coordinator_name, None);
        assert_eq!(minimal.limits, Some(default_project_agent_limits()));
        assert_eq!(minimal.capture_enabled, Some(true));
        assert_eq!(minimal.goal, None);
        assert_eq!(minimal.icon, None);
        assert_eq!(minimal.library_path, None);
        assert_eq!(
            minimal.coordinator_model_selection,
            json!({"provider": "codex", "instanceId": "codex", "model": "gpt-6-astra"})
        );
        let service_minimal = parse_configure_service_input(&minimal_payload).unwrap();
        assert_eq!(service_minimal.limits, None);
        assert_eq!(service_minimal.capture_enabled, None);

        let relative = parse_configure_input(&json!({
            "requestId": "req-3",
            "projectId": "hub-1",
            "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
            "libraryPath": "relative/library",
            "libraryRemoteUrl": null,
            "icon": null
        }))
        .unwrap();
        assert_eq!(relative.library_path, Some(Some("relative/library".to_string())));
        assert_eq!(relative.library_remote_url, Some(None));
        assert_eq!(relative.icon, Some(None));
    }

    #[test]
    fn parse_configure_input_rejects_invalid_payloads() {
        let base = json!({
            "requestId": "req-1",
            "projectId": "hub-1",
            "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"}
        });
        for key in ["requestId", "projectId", "coordinatorModelSelection"] {
            let mut missing = base.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(parse_configure_input(&missing).is_err(), "missing {key}");
        }
        let invalid_limits = json!({
            "maxConcurrentWorkers": 1,
            "maxNewWorkersPerTurn": 1,
            "maxWorkerCreationsPerGoal": 1,
            "maxAutomaticContinuationsPerGoal": 1,
            "maxRepairRoundsPerTask": 1
        });
        let mut missing_limit = invalid_limits.clone();
        missing_limit.as_object_mut().unwrap().remove("maxNewWorkersPerTurn");
        let invalid_cases = vec![
            json!({"requestId": "   "}),
            json!({"requestId": "x".repeat(257)}),
            json!({"requestId": null}),
            json!({"projectId": "   "}),
            json!({"projectId": 5}),
            json!({"coordinatorName": "   "}),
            json!({"coordinatorName": "x".repeat(161)}),
            json!({"coordinatorName": null}),
            json!({"coordinatorModelSelection": null}),
            json!({"coordinatorModelSelection": []}),
            json!({"coordinatorModelSelection": {"provider": "omp"}}),
            json!({"coordinatorProviderOptions": null}),
            json!({"coordinatorProviderOptions": []}),
            json!({"coordinatorProviderOptions": {"codex": 5}}),
            json!({"workerRouting": null}),
            json!({"workerRouting": "local"}),
            json!({"workerRouting": {"environment": "remote"}}),
            json!({"workerRouting": {"runtimeMode": "auto"}}),
            json!({"workerRouting": {"modelSelection": null}}),
            json!({"limits": null}),
            json!({"limits": {}}),
            json!({"limits": missing_limit}),
            json!({"captureEnabled": null}),
            json!({"captureEnabled": "true"}),
            json!({"expectedRevision": null}),
            json!({"expectedRevision": -1}),
            json!({"expectedRevision": 1.5}),
            json!({"expectedRevision": "1"}),
            json!({"importedInstructions": null}),
            json!({"importedInstructions": "x".repeat(256 * 1024 + 1)}),
            json!({"goal": null}),
            json!({"goal": "x".repeat(8_001)}),
            json!({"icon": ""}),
            json!({"icon": "   "}),
            json!({"icon": "x".repeat(65)}),
            json!({"icon": 5}),
            json!({"coordinatorIcon": ""}),
            json!({"coordinatorColor": "x".repeat(33)}),
            json!({"autoMemoryEnabled": null}),
            json!({"autoMemoryEnabled": 1}),
            json!({"userDisplayName": "   "}),
            json!({"userDisplayName": "x".repeat(121)}),
            json!({"greeting": "   "}),
            json!({"greeting": "x".repeat(2_001)}),
            json!({"libraryPath": ""}),
            json!({"libraryPath": "   "}),
            json!({"libraryPath": 5}),
            json!({"libraryRemoteUrl": "ftp://example.com/lib.git"}),
            json!({"libraryRemoteUrl": "-uhttps://example.com/lib.git"}),
            json!({"libraryRemoteUrl": "https://example.com/lib with spaces.git"}),
            json!({"libraryRemoteUrl": format!("https://example.com/{}", "x".repeat(2_048))}),
            json!({"libraryRemoteUrl": 5}),
            json!({"libraryPushOnChange": null}),
            json!({"libraryPushOnChange": "yes"}),
        ];
        for patch in invalid_cases {
            let mut payload = base.clone();
            let object = payload.as_object_mut().unwrap();
            for (key, value) in patch.as_object().unwrap() {
                object.insert(key.clone(), value.clone());
            }
            assert!(
                parse_configure_input(&payload).is_err(),
                "expected rejection for {patch}"
            );
        }
    }

    #[test]
    fn configure_enforces_principal_then_replays_receipt_before_access() {
        let fixture = ConfigureFixture::new();
        let prior = json!({"projectId": fixture.hub_id, "configured": true, "prior": true});
        save_receipt_row(&fixture.conn, "req-replay", &fixture.hub_id, "configure", &prior)
            .unwrap();
        fixture
            .conn
            .execute("DELETE FROM projection_projects", [])
            .unwrap();
        let payload = configure_payload(&fixture.hub_id, "req-replay");
        let disabled = json!({"providers": {"codex": {"enabled": false}}});
        let unavailable = vec![json!({"provider": "codex", "available": false})];

        for kind in ["coordinator", "worker", "group-member", "unmanaged"] {
            assert_eq!(
                error_of(fixture.run_with(
                    &payload,
                    &principal(kind, &fixture.hub_id),
                    &disabled,
                    &unavailable,
                )),
                (
                    "Only the user can configure Project Coordinator.".to_string(),
                    Some("forbidden")
                ),
                "expected rejection for {kind}"
            );
        }
        assert_eq!(
            fixture
                .run_with(&payload, &user_principal(), &disabled, &unavailable)
                .unwrap(),
            prior
        );
        assert!(fixture.commands().is_empty());
        assert_eq!(count_rows(&fixture.conn, "project_agent_configs"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 0);
    }

    #[test]
    fn configure_checks_project_then_config_then_provider_health_in_order() {
        let fixture = ConfigureFixture::new();
        let missing_id = format!("missing-{}", crate::orchestration_engine::uuid_v4());
        let disabled = json!({"providers": {"codex": {"enabled": false}}});
        let payload = configure_payload(&missing_id, "req-missing");
        assert_eq!(
            error_of(fixture.run(&payload, &user_principal())),
            (
                format!("Project \"{missing_id}\" was not found."),
                Some("not-found")
            )
        );

        let ordinary_id = format!("ordinary-{}", crate::orchestration_engine::uuid_v4());
        fixture
            .conn
            .execute(
                "INSERT INTO projection_projects VALUES (?1,'project','Ordinary',?2,NULL)",
                rusqlite::params![ordinary_id, std::env::temp_dir().to_string_lossy()],
            )
            .unwrap();
        assert_eq!(
            error_of(fixture.run(
                &configure_payload(&ordinary_id, "req-ordinary"),
                &user_principal()
            )),
            (
                "The coordinator is only available on hubs.".to_string(),
                Some("forbidden")
            )
        );

        let payload = configure_payload(&fixture.hub_id, "req-disabled");
        assert_eq!(
            error_of(fixture.run_with(
                &payload,
                &user_principal(),
                &disabled,
                &healthy_statuses()
            )),
            (
                "Codex is disabled in Settings > Providers.".to_string(),
                Some("invalid")
            )
        );

        fixture
            .conn
            .execute("DROP TABLE project_agent_configs", [])
            .unwrap();
        assert_eq!(
            error_of(fixture.run_with(
                &payload,
                &user_principal(),
                &disabled,
                &healthy_statuses()
            )),
            (
                "Failed to load project coordinator.".to_string(),
                Some("invalid")
            )
        );

        let fixture = ConfigureFixture::new();
        let payload = configure_payload(&fixture.hub_id, "req-unavailable");
        assert_eq!(
            error_of(fixture.run_with(
                &payload,
                &user_principal(),
                &provider_settings(),
                &[json!({
                    "provider": "codex",
                    "available": false,
                    "message": "Codex CLI (`codex`) is not installed or not on PATH."
                })]
            )),
            (
                "Codex CLI (`codex`) is not installed or not on PATH.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(
            error_of(fixture.run_with(
                &payload,
                &user_principal(),
                &provider_settings(),
                &[json!({"provider": "codex", "available": false})]
            )),
            (
                "Codex is not installed or not on PATH.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&fixture.conn, "project_agent_configs"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_receipts"), 0);
    }

    #[test]
    fn configure_first_setup_persists_defaults_and_replays() {
        let fixture = ConfigureFixture::new();
        let payload = json!({
            "requestId": "req-group-1",
            "projectId": fixture.hub_id,
            "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
            "userDisplayName": "Dilip",
            "goal": "Ship hubs",
            "icon": "folder",
            "autoMemoryEnabled": true
        });
        let overview = fixture.run(&payload, &user_principal()).unwrap();
        assert_eq!(overview["configured"], json!(true));
        assert_eq!(overview["projectId"], json!(fixture.hub_id));
        assert_eq!(overview["linkedProjectIds"], json!([]));
        assert_eq!(overview["goal"], Value::Null);
        assert_eq!(overview["digest"]["summary"], json!("Coordinator is ready."));
        assert_eq!(overview["digest"]["historicalCoverage"], json!("none"));
        assert_eq!(overview["blockers"], json!([]));
        assert_eq!(overview["workers"], json!([]));
        assert_eq!(overview["hubWorkItems"], json!([]));
        assert_eq!(overview["coordinatorStatus"], json!("idle"));
        assert_eq!(overview["recentOutcomes"].as_array().unwrap().len(), 1);
        assert_eq!(overview["recentOutcomes"][0]["kind"], json!("config-updated"));
        assert_eq!(overview["recentOutcomes"][0]["actorKind"], json!("user"));
        assert_eq!(overview["recentOutcomes"][0]["actorThreadId"], Value::Null);
        assert_eq!(overview["recentOutcomes"][0]["source"], Value::Null);
        assert_eq!(
            overview["recentOutcomes"][0]["summary"],
            json!("Configured Project Coordinator.")
        );

        let config = &overview["config"];
        assert_eq!(config["projectId"], json!(fixture.hub_id));
        assert_eq!(config["coordinatorName"], json!("Hub"));
        assert_eq!(
            config["coordinatorModelSelection"],
            json!({"provider": "codex", "instanceId": "codex", "model": "gpt-6-astra"})
        );
        assert_eq!(
            config["limits"],
            json!({
                "maxConcurrentWorkers": 3,
                "maxNewWorkersPerTurn": 8,
                "maxWorkerCreationsPerGoal": 40,
                "maxAutomaticContinuationsPerGoal": 20,
                "maxRepairRoundsPerTask": 2
            })
        );
        assert_eq!(config["captureEnabled"], json!(true));
        assert_eq!(config["enabled"], json!(true));
        assert_eq!(config["revision"], json!(2));
        assert_eq!(config["disabledAt"], Value::Null);
        assert_eq!(config["goal"], json!("Ship hubs"));
        assert_eq!(config["icon"], json!("folder"));
        assert_eq!(config["autoMemoryEnabled"], json!(true));
        assert_eq!(config["libraryPushOnChange"], json!(false));
        assert_eq!(config["pausedAt"], Value::Null);
        assert_eq!(config["archivedAt"], Value::Null);
        assert_eq!(config["pausedAutomationIds"], json!([]));
        assert_eq!(config["linkedProjectIds"], json!([]));
        assert!(config.get("coordinatorProviderOptions").is_none());
        assert!(config.get("workerRouting").is_none());
        assert!(config.get("libraryPath").is_none());
        assert!(config.get("libraryRemoteUrl").is_none());
        let thread_id = config["coordinatorThreadId"].as_str().unwrap().to_string();
        let automation_id = config["automationId"].as_str().unwrap().to_string();
        assert!(!thread_id.is_empty());
        assert!(!automation_id.is_empty());

        let commands = fixture.commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0]["type"], json!("thread.create"));
        assert_eq!(commands[0]["threadId"], json!(thread_id));
        assert_eq!(commands[0]["projectId"], json!(fixture.hub_id));
        assert_eq!(commands[0]["title"], json!("Hub"));
        assert_eq!(
            commands[0]["modelSelection"],
            json!({"provider": "codex", "instanceId": "codex", "model": "gpt-6-astra"})
        );
        assert_eq!(commands[0]["runtimeMode"], json!("approval-required"));
        assert_eq!(commands[0]["interactionMode"], json!("default"));
        assert_eq!(commands[0]["envMode"], json!("local"));
        assert_eq!(commands[0]["branch"], Value::Null);
        assert_eq!(commands[0]["worktreePath"], Value::Null);
        assert_eq!(commands[1]["type"], json!("thread.messages.import"));
        assert_eq!(commands[1]["threadId"], json!(thread_id));
        let message = &commands[1]["messages"][0];
        assert_eq!(message["messageId"], json!(welcome_message_id(&thread_id)));
        assert_eq!(message["role"], json!("assistant"));
        assert!(
            message["text"]
                .as_str()
                .unwrap()
                .contains("Hi Dilip, welcome to your new hub.")
        );

        assert_eq!(count_rows(&fixture.conn, "project_agent_document_heads"), 9);
        let instructions: String = fixture
            .conn
            .query_row(
                "SELECT content FROM project_agent_document_heads h \
                 JOIN project_agent_documents d ON d.project_id = h.project_id \
                   AND d.logical_path = h.logical_path AND d.revision = h.revision \
                 WHERE h.project_id = ?1 AND h.logical_path = 'instructions.md'",
                [&fixture.hub_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(instructions, "# Instructions\n\n");
        let automation: (String, String, String, i64) = fixture
            .conn
            .query_row(
                "SELECT source_thread_id, prompt, schedule_json, enabled FROM automation_definitions \
                 WHERE automation_id = ?1",
                [&automation_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(automation.0, thread_id);
        assert_eq!(automation.1, PROJECT_BOT_HEARTBEAT_PROMPT);
        assert_eq!(
            serde_json::from_str::<Value>(&automation.2).unwrap(),
            json!({"type": "project-event", "projectId": fixture.hub_id})
        );
        assert_eq!(automation.3, 1);

        let receipt: (String, String) = fixture
            .conn
            .query_row(
                "SELECT operation, result_json FROM project_agent_receipts WHERE request_id = ?1",
                ["req-group-1"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(receipt.0, "configure");
        assert_eq!(serde_json::from_str::<Value>(&receipt.1).unwrap(), overview);

        let activity: (i64, String, String, String) = fixture
            .conn
            .query_row(
                "SELECT sequence, actor_kind, summary, created_at FROM project_agent_activity \
                 WHERE project_id = ?1",
                [&fixture.hub_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(activity.0, 1);
        assert_eq!(activity.1, "user");
        assert_eq!(activity.2, "Configured Project Coordinator.");
        assert!(!activity.3.is_empty());

        let revision_before_replay = config["revision"].as_i64().unwrap();
        fixture.clear_commands();
        let replayed = fixture.run(&payload, &user_principal()).unwrap();
        assert_eq!(replayed, overview);
        assert!(fixture.commands().is_empty());
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 1);
        assert_eq!(
            fixture.config_row()[9].as_deref(),
            Some(revision_before_replay.to_string().as_str())
        );

        fixture
            .conn
            .execute(
                "INSERT INTO projection_messages (message_id, role, text, created_at, updated_at) \
                 VALUES (?1, 'assistant', 'existing', '2026-01-01', '2026-01-01')",
                [welcome_message_id(&thread_id)],
            )
            .unwrap();
        fixture.clear_commands();
        let updated = fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-group-2"),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(updated["config"]["coordinatorThreadId"], json!(thread_id));
        assert_eq!(updated["config"]["automationId"], json!(automation_id));
        assert_eq!(
            updated["config"]["revision"],
            json!(revision_before_replay + 1)
        );
        assert_eq!(updated["config"]["coordinatorName"], json!("Hub"));
        assert_eq!(updated["recentOutcomes"][0]["summary"], json!("Updated Project Coordinator settings."));
        assert!(fixture
            .commands()
            .iter()
            .all(|command| command["type"] != json!("thread.create")));
        assert!(fixture
            .commands()
            .iter()
            .all(|command| command["type"] != json!("thread.messages.import")));
        assert!(fixture
            .commands()
            .iter()
            .all(|command| command["type"] != json!("thread.meta.update")));
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 2);
    }

    #[test]
    fn configure_adopts_reusable_coordinator_thread_and_heartbeat_automation() {
        let fixture = ConfigureFixture::new();
        insert_projection_thread(
            &fixture.conn,
            "coord-existing",
            &fixture.hub_id,
            "Hub Coordinator",
            "2026-01-01T00:00:00.000Z",
        );
        insert_heartbeat_automation(
            &fixture.conn,
            "auto-wrong-schedule",
            &fixture.hub_id,
            "coord-existing",
            &json!({"type": "interval", "intervalSeconds": 60}),
            "untouched",
        );
        insert_heartbeat_automation(
            &fixture.conn,
            "auto-existing",
            &fixture.hub_id,
            "coord-existing",
            &json!({"type": "project-event", "projectId": fixture.hub_id}),
            "old prompt",
        );

        let payload = configure_payload(&fixture.hub_id, "req-adopt");
        let overview = fixture.run(&payload, &user_principal()).unwrap();
        assert_eq!(
            overview["config"]["coordinatorThreadId"],
            json!("coord-existing")
        );
        assert_eq!(overview["config"]["automationId"], json!("auto-existing"));
        assert_eq!(overview["config"]["revision"], json!(1));
        let commands = fixture.commands();
        assert!(commands
            .iter()
            .all(|command| command["type"] != json!("thread.create")));
        let prompt: String = fixture
            .conn
            .query_row(
                "SELECT prompt FROM automation_definitions WHERE automation_id = 'auto-existing'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prompt, PROJECT_BOT_HEARTBEAT_PROMPT);
        let wrong_prompt: String = fixture
            .conn
            .query_row(
                "SELECT prompt FROM automation_definitions WHERE automation_id = 'auto-wrong-schedule'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wrong_prompt, "untouched");
    }

    #[test]
    fn configure_merges_null_clears_defaults_lifecycle_and_expected_revision() {
        let fixture = ConfigureFixture::new();
        let custom_library = std::env::temp_dir().join(format!(
            "synara-configure-library-{}",
            crate::orchestration_engine::uuid_v4()
        ));
        let custom_library_text = custom_library.to_string_lossy().to_string();
        let custom_limits = json!({
            "maxConcurrentWorkers": 2,
            "maxNewWorkersPerTurn": 3,
            "maxWorkerCreationsPerGoal": 4,
            "maxAutomaticContinuationsPerGoal": 5,
            "maxRepairRoundsPerTask": 1
        });
        let first = fixture
            .run(
                &json!({
                    "requestId": "req-merge-1",
                    "projectId": fixture.hub_id,
                    "coordinatorName": "First",
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                    "coordinatorProviderOptions": {"codex": {"binaryPath": "/bin/codex"}},
                    "workerRouting": {"environment": "local", "runtimeMode": "full-access"},
                    "limits": custom_limits,
                    "captureEnabled": false,
                    "goal": "Ship hubs",
                    "icon": "folder",
                    "coordinatorIcon": "star",
                    "coordinatorColor": "#112233",
                    "autoMemoryEnabled": true,
                    "libraryPath": custom_library_text,
                    "libraryRemoteUrl": "https://example.com/library.git",
                    "libraryPushOnChange": true,
                    "importedInstructions": "  imported instructions  "
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(first["config"]["coordinatorName"], json!("First"));
        assert_eq!(first["config"]["limits"], custom_limits);
        assert_eq!(first["config"]["captureEnabled"], json!(false));
        assert_eq!(
            first["config"]["coordinatorProviderOptions"],
            json!({"codex": {"binaryPath": "/bin/codex"}})
        );
        assert_eq!(
            first["config"]["workerRouting"],
            json!({"environment": "local", "runtimeMode": "full-access"})
        );
        assert_eq!(first["config"]["libraryPath"], json!(custom_library_text));
        assert_eq!(
            first["config"]["libraryRemoteUrl"],
            json!("https://example.com/library.git")
        );
        assert_eq!(first["config"]["libraryPushOnChange"], json!(true));
        assert_eq!(first["config"]["autoMemoryEnabled"], json!(true));
        assert_eq!(first["config"]["revision"], json!(2));
        let first_thread = first["config"]["coordinatorThreadId"].as_str().unwrap().to_string();
        let first_automation = first["config"]["automationId"].as_str().unwrap().to_string();
        let imported: String = fixture
            .conn
            .query_row(
                "SELECT content FROM project_agent_documents WHERE project_id = ?1 \
                 AND logical_path = 'instructions.md' AND revision = 1",
                [&fixture.hub_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(imported, "  imported instructions  ");
        assert_eq!(first["recentOutcomes"].as_array().unwrap().len(), 2);
        assert_eq!(first["recentOutcomes"][0]["kind"], json!("config-updated"));
        assert_eq!(first["recentOutcomes"][1]["kind"], json!("document-written"));
        assert_eq!(
            first["recentOutcomes"][1]["source"],
            json!({"path": "instructions.md"})
        );

        fixture
            .conn
            .execute(
                "UPDATE project_agent_configs SET paused_at = '2026-02-01T00:00:00.000Z', \
                 archived_at = '2026-02-02T00:00:00.000Z', \
                 paused_automation_ids = '[\"auto-x\"]', \
                 disabled_at = '2026-01-05T00:00:00.000Z' WHERE project_id = ?1",
                [&fixture.hub_id],
            )
            .unwrap();

        fixture.clear_commands();
        let second = fixture
            .run(
                &json!({
                    "requestId": "req-merge-2",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                    "expectedRevision": 2,
                    "importedInstructions": "replacement ignored"
                }),
                &user_principal(),
            )
            .unwrap();
        let second_config = &second["config"];
        assert_eq!(second_config["coordinatorName"], json!("Hub"));
        assert_eq!(second_config["coordinatorThreadId"], json!(first_thread));
        assert_eq!(second_config["automationId"], json!(first_automation));
        assert_eq!(second_config["revision"], json!(3));
        assert_eq!(second_config["limits"], custom_limits);
        assert_eq!(second_config["captureEnabled"], json!(false));
        assert_eq!(second_config["goal"], json!("Ship hubs"));
        assert_eq!(second_config["icon"], json!("folder"));
        assert_eq!(second_config["coordinatorIcon"], json!("star"));
        assert_eq!(second_config["coordinatorColor"], json!("#112233"));
        assert_eq!(
            second_config["coordinatorProviderOptions"],
            json!({"codex": {"binaryPath": "/bin/codex"}})
        );
        assert_eq!(
            second_config["workerRouting"],
            json!({"environment": "local", "runtimeMode": "full-access"})
        );
        assert_eq!(second_config["autoMemoryEnabled"], json!(true));
        assert_eq!(second_config["libraryPath"], json!(custom_library_text));
        assert_eq!(
            second_config["libraryRemoteUrl"],
            json!("https://example.com/library.git")
        );
        assert_eq!(second_config["libraryPushOnChange"], json!(true));
        assert_eq!(second_config["pausedAt"], json!("2026-02-01T00:00:00.000Z"));
        assert_eq!(second_config["archivedAt"], json!("2026-02-02T00:00:00.000Z"));
        assert_eq!(second_config["pausedAutomationIds"], json!(["auto-x"]));
        assert_eq!(second_config["disabledAt"], Value::Null);
        let instructions_after: String = fixture
            .conn
            .query_row(
                "SELECT content FROM project_agent_documents WHERE project_id = ?1 \
                 AND logical_path = 'instructions.md' ORDER BY revision DESC LIMIT 1",
                [&fixture.hub_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(instructions_after, "  imported instructions  ");
        assert!(fixture
            .commands()
            .iter()
            .all(|command| command["type"] != json!("thread.create")));
        assert_eq!(
            count_rows(
                &fixture.conn,
                "project_agent_activity"
            ),
            3
        );

        let mismatch_activity = count_rows(&fixture.conn, "project_agent_activity");
        let mismatch_updated_at = fixture.config_row()[11].clone();
        fixture.clear_commands();
        assert_eq!(
            error_of(fixture.run(
                &json!({
                    "requestId": "req-merge-conflict",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                    "expectedRevision": 2
                }),
                &user_principal()
            )),
            (
                "Coordinator settings changed. Reload and retry.".to_string(),
                Some("conflict")
            )
        );
        assert_eq!(fixture.config_row()[9].as_deref(), Some("3"));
        assert_eq!(fixture.config_row()[11], mismatch_updated_at);
        assert_eq!(
            count_rows(&fixture.conn, "project_agent_activity"),
            mismatch_activity
        );
        assert!(fixture.commands().is_empty());
        let conflict_receipt = fixture
            .conn
            .query_row(
                "SELECT COUNT(*) FROM project_agent_receipts WHERE request_id = 'req-merge-conflict'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(conflict_receipt, 0);

        let cleared = fixture
            .run(
                &json!({
                    "requestId": "req-merge-3",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                    "expectedRevision": 3,
                    "icon": null,
                    "coordinatorIcon": null,
                    "coordinatorColor": null,
                    "libraryPath": null,
                    "libraryRemoteUrl": null
                }),
                &user_principal(),
            )
            .unwrap();
        let cleared_config = &cleared["config"];
        assert_eq!(cleared_config["revision"], json!(4));
        assert!(cleared_config.get("icon").is_none());
        assert!(cleared_config.get("coordinatorIcon").is_none());
        assert!(cleared_config.get("coordinatorColor").is_none());
        assert!(cleared_config.get("libraryPath").is_none());
        assert!(cleared_config.get("libraryRemoteUrl").is_none());
        assert_eq!(cleared_config["goal"], json!("Ship hubs"));
        assert_eq!(cleared_config["libraryPushOnChange"], json!(true));
        assert_eq!(cleared_config["limits"], custom_limits);
        assert_eq!(cleared_config["captureEnabled"], json!(false));
        assert_eq!(cleared_config["autoMemoryEnabled"], json!(true));
        assert_eq!(
            cleared_config["coordinatorProviderOptions"],
            json!({"codex": {"binaryPath": "/bin/codex"}})
        );
        assert_eq!(
            cleared_config["workerRouting"],
            json!({"environment": "local", "runtimeMode": "full-access"})
        );
        assert_eq!(cleared_config["pausedAt"], json!("2026-02-01T00:00:00.000Z"));
        assert_eq!(cleared_config["archivedAt"], json!("2026-02-02T00:00:00.000Z"));
        assert_eq!(cleared_config["pausedAutomationIds"], json!(["auto-x"]));
        let row = fixture.config_row();
        assert_eq!(row[14], None);
        assert_eq!(row[15], None);
        assert_eq!(row[16], None);
        assert_eq!(row[18], None);
        assert_eq!(row[19], None);
        assert_eq!(row[13].as_deref(), Some("Ship hubs"));
        let _ = std::fs::remove_dir_all(custom_library);
    }

    #[test]
    fn configure_rejects_relative_and_parent_library_paths() {
        let fixture = ConfigureFixture::new();
        for bad_path in ["relative/library", "/tmp/../library"] {
            let result = fixture.run(
                &json!({
                    "requestId": format!("req-bad-{bad_path}"),
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                    "libraryPath": bad_path
                }),
                &user_principal(),
            );
            assert_eq!(
                error_of(result),
                (
                    "libraryPath must be an absolute path without '..' segments.".to_string(),
                    Some("invalid")
                ),
                "path {bad_path}"
            );
        }
        assert_eq!(count_rows(&fixture.conn, "project_agent_configs"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 0);
    }

    #[test]
    fn configure_model_change_rebinds_normalized_thread_only_when_changed() {
        let fixture = ConfigureFixture::new();
        let first = fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-model-1"),
                &user_principal(),
            )
            .unwrap();
        let thread_id = first["config"]["coordinatorThreadId"]
            .as_str()
            .unwrap()
            .to_string();
        let automation_id = first["config"]["automationId"]
            .as_str()
            .unwrap()
            .to_string();

        fixture
            .conn
            .execute(
                "UPDATE project_agent_configs SET coordinator_model_selection_json = \
                 '{\"provider\":\"codex\",\"model\":\"gpt-6-astra\"}' WHERE project_id = ?1",
                [&fixture.hub_id],
            )
            .unwrap();
        fixture.clear_commands();
        let unchanged = fixture
            .run(
                &json!({
                    "requestId": "req-model-2",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                    "expectedRevision": 2
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(unchanged["config"]["revision"], json!(3));
        assert!(fixture
            .commands()
            .iter()
            .all(|command| command["type"] != json!("thread.meta.update")));

        fixture.clear_commands();
        let next_model = json!({"provider": "claudeAgent", "model": "claude-sonnet-5"});
        let changed = fixture
            .run(
                &json!({
                    "requestId": "req-model-3",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": next_model,
                    "expectedRevision": 3
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(
            changed["config"]["coordinatorModelSelection"],
            json!({
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet-5"
            })
        );
        assert_eq!(changed["config"]["revision"], json!(4));
        let commands = fixture.commands();
        let meta = commands
            .iter()
            .find(|command| command["type"] == json!("thread.meta.update"))
            .expect("expected thread.meta.update");
        assert_eq!(meta["threadId"], json!(thread_id));
        assert_eq!(
            meta["modelSelection"],
            json!({
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet-5"
            })
        );
        assert!(commands
            .iter()
            .all(|command| command["type"] != json!("thread.session.stop")));
        assert!(commands
            .iter()
            .all(|command| command["type"] != json!("thread.create")));
        let stored_model: String = fixture
            .conn
            .query_row(
                "SELECT model_selection_json FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored_model).unwrap(),
            json!({
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet-5"
            })
        );
    }

    #[test]
    fn configure_maps_config_save_and_receipt_persistence_failures() {
        let fixture = ConfigureFixture::new();
        fixture
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_config_insert BEFORE INSERT ON project_agent_configs \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        assert_eq!(
            error_of(fixture.run(
                &configure_payload(&fixture.hub_id, "req-save-fail"),
                &user_principal()
            )),
            (
                "Failed to save coordinator configuration.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&fixture.conn, "project_agent_configs"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_receipts"), 0);
        assert!(fixture.commands().iter().all(|command| {
            command["type"] != json!("thread.messages.import")
        }));

        let fixture = ConfigureFixture::new();
        fixture
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_config_update BEFORE UPDATE ON project_agent_configs \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        assert_eq!(
            error_of(fixture.run(
                &configure_payload(&fixture.hub_id, "req-link-fail"),
                &user_principal()
            )),
            (
                "Failed to link project automation.".to_string(),
                Some("invalid")
            )
        );
        let row = fixture.config_row();
        assert_eq!(row[8], None);
        assert_eq!(row[9].as_deref(), Some("1"));
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 0);
        assert_eq!(count_rows(&fixture.conn, "project_agent_receipts"), 0);

        let fixture = ConfigureFixture::new();
        fixture
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_receipt_insert BEFORE INSERT ON project_agent_receipts \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        assert_eq!(
            error_of(fixture.run(
                &configure_payload(&fixture.hub_id, "req-receipt-fail"),
                &user_principal()
            )),
            (
                "Failed to persist request receipt.".to_string(),
                Some("invalid")
            )
        );
        assert_eq!(count_rows(&fixture.conn, "project_agent_configs"), 1);
        assert_eq!(count_rows(&fixture.conn, "project_agent_activity"), 1);
        assert!(!fixture.commands().is_empty());
    }

    #[test]
    fn configure_model_change_queues_run_now_only_when_workers_are_watched_and_active() {
        let fixture = ConfigureFixture::new();
        let first = fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-tail-1"),
                &user_principal(),
            )
            .unwrap();
        let automation_id = first["config"]["automationId"]
            .as_str()
            .unwrap()
            .to_string();
        let thread_id = first["config"]["coordinatorThreadId"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);

        let next_model = json!({"provider": "claudeAgent", "model": "claude-sonnet-5"});
        let second = fixture
            .run(
                &json!({
                    "requestId": "req-tail-2",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": next_model,
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(second["config"]["revision"], json!(3));
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        let stored_model: String = fixture
            .conn
            .query_row(
                "SELECT model_selection_json FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stored_model).unwrap(),
            json!({
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet-5"
            })
        );

        insert_managed_worker(&fixture.conn, &fixture.hub_id, "worker-1");
        fixture
            .run(
                &json!({
                    "requestId": "req-tail-3",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 1);
        let run = fixture
            .conn
            .query_row(
                "SELECT automation_id, project_id, thread_id, trigger_type, status, \
                 deferred_until, permission_snapshot_json FROM automation_runs",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(run.0, automation_id);
        assert_eq!(run.1, fixture.hub_id);
        assert_eq!(run.2.as_deref(), Some(thread_id.as_str()));
        assert_eq!(run.3, "manual");
        assert_eq!(run.4, "pending");
        assert_eq!(run.5, None);
        let snapshot: Value = serde_json::from_str(&run.6).unwrap();
        assert_eq!(snapshot["provider"], json!("codex"));
        assert_eq!(snapshot["modelSelection"]["model"], json!("gpt-6-astra"));
        let iteration_count: i64 = fixture
            .conn
            .query_row(
                "SELECT iteration_count FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(iteration_count, 1);

        fixture
            .conn
            .execute(
                "UPDATE project_agent_configs SET paused_at = '2026-02-01T00:00:00.000Z' \
                 WHERE project_id = ?1",
                [&fixture.hub_id],
            )
            .unwrap();
        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET prompt = 'stale' WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        let paused = fixture
            .run(
                &json!({
                    "requestId": "req-tail-4",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": next_model,
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(
            paused["config"]["pausedAt"],
            json!("2026-02-01T00:00:00.000Z")
        );
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 1);
        let prompt: String = fixture
            .conn
            .query_row(
                "SELECT prompt FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prompt, PROJECT_BOT_HEARTBEAT_PROMPT);
        let paused_model: String = fixture
            .conn
            .query_row(
                "SELECT model_selection_json FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&paused_model).unwrap(),
            json!({
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet-5"
            })
        );

        fixture
            .conn
            .execute(
                "UPDATE project_agent_configs SET paused_at = NULL, \
                 archived_at = '2026-02-02T00:00:00.000Z' WHERE project_id = ?1",
                [&fixture.hub_id],
            )
            .unwrap();
        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET prompt = 'stale' WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        let archived = fixture
            .run(
                &json!({
                    "requestId": "req-tail-5",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(
            archived["config"]["archivedAt"],
            json!("2026-02-02T00:00:00.000Z")
        );
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 1);
        let prompt: String = fixture
            .conn
            .query_row(
                "SELECT prompt FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prompt, PROJECT_BOT_HEARTBEAT_PROMPT);
        let archived_model: String = fixture
            .conn
            .query_row(
                "SELECT model_selection_json FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&archived_model).unwrap(),
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-6-astra"
            })
        );
    }

    #[test]
    fn configure_run_now_watches_only_non_archived_assigned_tasks() {
        let fixture = ConfigureFixture::new();
        fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-watch-1"),
                &user_principal(),
            )
            .unwrap();
        insert_assigned_task(
            &fixture.conn,
            "task-archived",
            &fixture.hub_id,
            "thread-archived",
            true,
        );
        fixture
            .run(
                &json!({
                    "requestId": "req-watch-2",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "claudeAgent", "model": "claude-sonnet-5"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);

        insert_assigned_task(
            &fixture.conn,
            "task-live",
            &fixture.hub_id,
            "thread-live",
            false,
        );
        fixture
            .run(
                &json!({
                    "requestId": "req-watch-3",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 1);
    }

    #[test]
    fn configure_heartbeat_reconciliation_respects_state_and_swallows_errors() {
        let fixture = ConfigureFixture::new();
        let first = fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-heart-1"),
                &user_principal(),
            )
            .unwrap();
        let automation_id = first["config"]["automationId"]
            .as_str()
            .unwrap()
            .to_string();

        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET prompt = 'stale', \
                 next_run_at = '2026-01-02T00:00:00.000Z', \
                 updated_at = '2026-01-01T00:00:00.000Z' WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-heart-2"),
                &user_principal(),
            )
            .unwrap();
        let reconciled = fixture
            .conn
            .query_row(
                "SELECT prompt, next_run_at, schedule_json, updated_at \
                 FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(reconciled.0, PROJECT_BOT_HEARTBEAT_PROMPT);
        assert_eq!(reconciled.1, None);
        assert_eq!(
            serde_json::from_str::<Value>(&reconciled.2).unwrap(),
            json!({"type": "project-event", "projectId": fixture.hub_id})
        );
        assert_ne!(reconciled.3, "2026-01-01T00:00:00.000Z");

        let unchanged_updated_at = reconciled.3;
        fixture
            .run(
                &configure_payload(&fixture.hub_id, "req-heart-3"),
                &user_principal(),
            )
            .unwrap();
        let current_prompt_updated_at: String = fixture
            .conn
            .query_row(
                "SELECT updated_at FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(current_prompt_updated_at, unchanged_updated_at);

        insert_managed_worker(&fixture.conn, &fixture.hub_id, "worker-heart");
        let next_model = json!({"provider": "claudeAgent", "model": "claude-sonnet-5"});
        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET prompt = 'stale', \
                 archived_at = '2026-03-01T00:00:00.000Z', \
                 updated_at = '2026-01-01T00:00:00.000Z' WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        let archived = fixture
            .run(
                &json!({
                    "requestId": "req-heart-4",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": next_model,
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(archived["configured"], json!(true));
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        let archived_state = fixture
            .conn
            .query_row(
                "SELECT prompt, model_selection_json, updated_at \
                 FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(archived_state.0, "stale");
        assert_eq!(
            serde_json::from_str::<Value>(&archived_state.1).unwrap(),
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-6-astra"
            })
        );
        assert_eq!(archived_state.2, "2026-01-01T00:00:00.000Z");

        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET archived_at = NULL, \
                 proposal_state = 'pending', updated_at = '2026-01-01T00:00:00.000Z' \
                 WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        fixture
            .run(
                &json!({
                    "requestId": "req-heart-5",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        let pending_state = fixture
            .conn
            .query_row(
                "SELECT prompt, model_selection_json, updated_at \
                 FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(pending_state.0, "stale");
        assert_eq!(
            serde_json::from_str::<Value>(&pending_state.1).unwrap(),
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-6-astra"
            })
        );
        assert_eq!(pending_state.2, "2026-01-01T00:00:00.000Z");

        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET proposal_state = NULL, enabled = 0, \
                 disabled_reason = 'failures' WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        fixture
            .run(
                &json!({
                    "requestId": "req-heart-6",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": next_model,
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        let disabled_state = fixture
            .conn
            .query_row(
                "SELECT prompt, model_selection_json FROM automation_definitions \
                 WHERE automation_id = ?1",
                [&automation_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap();
        assert_eq!(disabled_state.0, PROJECT_BOT_HEARTBEAT_PROMPT);
        assert_eq!(
            serde_json::from_str::<Value>(&disabled_state.1).unwrap(),
            json!({
                "provider": "claudeAgent",
                "instanceId": "claudeAgent",
                "model": "claude-sonnet-5"
            })
        );

        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET enabled = 1, disabled_reason = NULL, \
                 target_thread_id = NULL WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        fixture
            .run(
                &json!({
                    "requestId": "req-heart-7",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        let updated_model: String = fixture
            .conn
            .query_row(
                "SELECT model_selection_json FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&updated_model).unwrap(),
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-6-astra"
            })
        );

        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET target_thread_id = source_thread_id, \
                 prompt = 'stale' WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        fixture
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_automation_update BEFORE UPDATE ON automation_definitions \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        let activity_before = count_rows(&fixture.conn, "project_agent_activity");
        let receipt_before = count_rows(&fixture.conn, "project_agent_receipts");
        let swallowed = fixture
            .run(
                &json!({
                    "requestId": "req-heart-8",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": next_model,
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(swallowed["configured"], json!(true));
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        assert_eq!(
            count_rows(&fixture.conn, "project_agent_activity"),
            activity_before + 1
        );
        assert_eq!(
            count_rows(&fixture.conn, "project_agent_receipts"),
            receipt_before + 1
        );
        let swallowed_model: String = fixture
            .conn
            .query_row(
                "SELECT model_selection_json FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&swallowed_model).unwrap(),
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-6-astra"
            })
        );
        let swallowed_prompt: String = fixture
            .conn
            .query_row(
                "SELECT prompt FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(swallowed_prompt, "stale");

        fixture
            .conn
            .execute_batch("DROP TRIGGER fail_automation_update;")
            .unwrap();
        fixture
            .conn
            .execute(
                "UPDATE automation_definitions SET model_selection_json = ?2 \
                 WHERE automation_id = ?1",
                rusqlite::params![
                    automation_id,
                    json!({
                        "provider": "claudeAgent",
                        "instanceId": "claudeAgent",
                        "model": "claude-sonnet-5"
                    })
                    .to_string(),
                ],
            )
            .unwrap();
        fixture
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_run_insert BEFORE INSERT ON automation_runs \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
            )
            .unwrap();
        let run_failure = fixture
            .run(
                &json!({
                    "requestId": "req-heart-9",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(run_failure["configured"], json!(true));
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        let after_run_failure: (String, i64) = fixture
            .conn
            .query_row(
                "SELECT model_selection_json, iteration_count FROM automation_definitions \
                 WHERE automation_id = ?1",
                [&automation_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&after_run_failure.0).unwrap(),
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-6-astra"
            })
        );
        assert_eq!(after_run_failure.1, 0);

        fixture
            .conn
            .execute_batch("DROP TRIGGER fail_run_insert;")
            .unwrap();
        fixture
            .conn
            .execute(
                "DELETE FROM automation_definitions WHERE automation_id = ?1",
                [&automation_id],
            )
            .unwrap();
        let missing = fixture
            .run(
                &json!({
                    "requestId": "req-heart-10",
                    "projectId": fixture.hub_id,
                    "coordinatorModelSelection": {"provider": "codex", "model": "gpt-6-astra"},
                }),
                &user_principal(),
            )
            .unwrap();
        assert_eq!(missing["configured"], json!(true));
        assert_eq!(count_rows(&fixture.conn, "automation_runs"), 0);
        assert_eq!(count_rows(&fixture.conn, "automation_definitions"), 0);
    }

    #[test]
    fn project_lock_is_fifo_and_drops_unused_entries() {
        let key = format!(
            "synara-project-lock-test-{}",
            crate::orchestration_engine::uuid_v4()
        );
        let first = acquire_project_lock(&key);
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut threads = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        for index in 1..=2usize {
            let key = key.clone();
            let order = Arc::clone(&order);
            threads.push(std::thread::spawn(move || {
                let _permit = acquire_project_lock(&key);
                lock_recover(&order).push(index);
            }));
            let expected_ticket = index as u64;
            while lock_recover(&first.entry.state).next_ticket <= expected_ticket {
                assert!(
                    std::time::Instant::now() < deadline,
                    "queued project lock waiters did not register"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert!(lock_recover(&order).is_empty());
        drop(first);
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock_recover(&order), vec![1, 2]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while keyed_library_locks(KeyedLibraryLockKind::Project)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&key)
        {
            assert!(
                std::time::Instant::now() < deadline,
                "unused project lock was not dropped"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
