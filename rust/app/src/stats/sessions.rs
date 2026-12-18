mod antigravity;
mod parser;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const MAX_LINE: u64 = 16 * 1024 * 1024;

fn transcripts(root: PathBuf, since: i64, codex: bool, files: &mut Vec<Vec<Value>>) {
    let mut dirs = vec![root];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            if !kind.is_file() || path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                if chrono::DateTime::<chrono::Utc>::from(modified).timestamp_millis() < since {
                    continue;
                }
            }
            if let Ok(rows) = read_file(&path, codex) {
                if !rows.is_empty() {
                    files.push(rows);
                }
            }
        }
    }
}

fn read_file(path: &Path, codex: bool) -> std::io::Result<Vec<Value>> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    let mut line = Vec::new();
    let mut state = parser::Codex::default();
    let mut rows = Vec::new();
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if count as u64 > MAX_LINE {
            if !line.ends_with(b"\n") {
                reader.skip_until(b'\n')?;
            }
            continue;
        }
        let Ok(event) = serde_json::from_slice(&line) else {
            continue;
        };
        let row = if codex {
            state.parse(&event)
        } else {
            parser::claude(&event)
        };
        if let Some(row) = row {
            rows.push(row);
        }
    }
    // Request-level usage can follow the cumulative event for the same turn.
    if codex {
        let ledger: HashSet<String> = rows
            .iter()
            .filter(|r| r["kind"] == "usage" && !r["dedupeKey"].is_null())
            .filter_map(|r| r["codexTurnId"].as_str().map(String::from))
            .collect();
        rows.retain(|r| {
            !r["dedupeKey"].is_null()
                || !r["codexTurnId"]
                    .as_str()
                    .is_some_and(|id| ledger.contains(id))
        });
    }
    Ok(rows)
}

fn merge_response(first: &mut Value, next: &Value) {
    let writes = |row: &Value| {
        super::n(&row["tokens"]["cacheWrite5mTokens"])
            + super::n(&row["tokens"]["cacheWrite1hTokens"])
    };
    let total = writes(first).max(writes(next));
    for field in [
        "inputTokens",
        "outputTokens",
        "cacheReadTokens",
        "cacheWrite1hTokens",
    ] {
        first["tokens"][field] =
            json!(super::n(&first["tokens"][field]).max(super::n(&next["tokens"][field])));
    }
    first["tokens"]["cacheWrite5mTokens"] =
        json!(total - super::n(&first["tokens"]["cacheWrite1hTokens"]));
    if next["fast"] == true {
        first["fast"] = json!(true);
    }
    if !next["reportedCostUsd"].is_null() {
        first["reportedCostUsd"] =
            json!(super::n(&first["reportedCostUsd"]).max(super::n(&next["reportedCostUsd"])));
    }
}

fn merge_streamed_usage(files: &mut [Vec<Value>]) {
    let mut first_seen: HashMap<String, &mut Value> = HashMap::new();
    for row in files.iter_mut().flatten() {
        if row["provider"] != "claudeAgent" || row["kind"] != "usage" {
            continue;
        }
        let Some(key) = row["dedupeKey"].as_str() else {
            continue;
        };
        if let Some(previous) = first_seen.get_mut(key) {
            merge_response(previous, row);
        } else {
            first_seen.insert(key.to_owned(), row);
        }
    }
}

pub(super) fn conversation_ids(conn: &rusqlite::Connection) -> HashMap<String, String> {
    super::query_rows(conn,"SELECT thread_id, resume_cursor_json FROM provider_session_runtime WHERE provider_name = 'antigravity'")
        .into_iter().filter_map(|row|{
            let cursor:Value=serde_json::from_str(row["resume_cursor_json"].as_str()?).ok()?;
            let id=cursor.as_str().or_else(||["sessionId","conversationId","providerThreadId","id"].iter().find_map(|key|cursor[*key].as_str()))?;
            Some((row["thread_id"].as_str()?.to_owned(),id.to_owned()))
        }).collect()
}

fn digest(id: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(id.as_bytes()))
}

pub(super) fn archive_digest(conn: &rusqlite::Connection, thread: &str) -> Option<String> {
    conversation_ids(conn).get(thread).map(|id| digest(id))
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn profile_dirs(provider: &str) -> impl Iterator<Item = PathBuf> {
    let path = PathBuf::from(crate::todo::state_dir())
        .join("provider-homes")
        .join(provider);
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

// Antigravity records actual request usage. Replace only matching context
// deltas with in-window requests, keeping Synara's own turn and attribution.
pub(super) fn conversations(
    device: bool,
    from: i64,
    to: i64,
    tokens: &mut Vec<Value>,
    reported: &HashSet<String>,
) -> Vec<Vec<Value>> {
    let homes = user_home().into_iter().chain(profile_dirs("gemini"));
    conversations_in(homes, device, from, to, tokens, reported)
}

fn conversations_in(
    homes: impl IntoIterator<Item = PathBuf>,
    device: bool,
    from: i64,
    to: i64,
    tokens: &mut Vec<Value>,
    reported: &HashSet<String>,
) -> Vec<Vec<Value>> {
    let mut files = Vec::new();
    let mut linked: HashMap<String, Vec<usize>> = HashMap::new();
    let mut legacy_archive = false;
    let mut archived = HashSet::new();
    for (index, row) in tokens
        .iter()
        .enumerate()
        .filter(|(_, r)| r["provider"] == "antigravity")
    {
        if let Some(id) = row["conversationId"].as_str() {
            linked.entry(id.to_owned()).or_default().push(index);
        }
        if let Some(id) = row["archivedAntigravityDigest"].as_str() {
            archived.insert(id.to_owned());
        } else if row["archived"] == true {
            legacy_archive = true;
        }
    }
    if linked.is_empty() && (!device || legacy_archive) {
        return files;
    }
    let mut replaced = HashSet::new();
    for home in homes {
        let dir = home.join(".gemini/antigravity-cli/conversations");
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "db")
                || !entry.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|v| v.to_str()) else {
                continue;
            };
            let indices = linked.get(id);
            if reported.contains(id)
                || replaced.contains(id)
                || (indices.is_none()
                    && (!device || legacy_archive || archived.contains(&digest(id))))
            {
                continue;
            }
            let Ok(time) = entry.metadata().and_then(|meta| meta.modified()) else {
                continue;
            };
            let modified = chrono::DateTime::<chrono::Utc>::from(time).timestamp_millis();
            if indices.is_none() && modified < from && !path.with_extension("db-wal").exists() {
                continue;
            }
            let Some(mut events) = antigravity::read(&path, id, modified) else {
                continue;
            };
            if let Some(indices) = indices {
                events.retain(|row| {
                    row["kind"] == "usage"
                        && row["timestampMs"]
                            .as_i64()
                            .is_some_and(|at| (from..to).contains(&at))
                });
                if events.is_empty() {
                    continue;
                }
                let mut origins = Vec::<(&str, f64)>::new();
                let mut project = Value::Null;
                for &index in indices {
                    let row = &tokens[index];
                    if project.is_null() && row["projectId"].is_string() && row["title"].is_string()
                    {
                        project = json!({"projectId":row["projectId"],"title":row["title"]});
                    }
                    let origin = super::origin_str(row["origin"].as_str().unwrap_or_default());
                    let count = super::n(&row["tokens"]).max(0.);
                    if let Some((_, total)) = origins.iter_mut().find(|v| v.0 == origin) {
                        *total += count;
                    } else {
                        origins.push((origin, count));
                    }
                }
                let origin = origins
                    .iter()
                    .rev()
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|v| v.0);
                for event in &mut events {
                    event["project"] = project.clone();
                    event["origin"] = json!(origin);
                }
                replaced.insert(id.to_string());
            }
            if !events.is_empty() {
                files.push(events);
            }
        }
    }
    tokens.retain(|row| {
        !row["conversationId"]
            .as_str()
            .is_some_and(|id| replaced.contains(id))
    });
    files
}

pub(super) fn roots(conn: &rusqlite::Connection) -> Vec<Value> {
    super::query_rows(conn,"SELECT workspace_root AS path, project_id, title, kind FROM projection_projects WHERE deleted_at IS NULL
        UNION SELECT t.worktree_path, p.project_id, p.title, p.kind FROM projection_threads t
        JOIN projection_projects p ON p.project_id=t.project_id AND p.deleted_at IS NULL WHERE t.worktree_path IS NOT NULL")
    .into_iter().filter_map(|row|{
        let path=row["path"].as_str().filter(|s|!s.is_empty())?;
        let project=(row["kind"]=="project" && row["title"].is_string()).then(||json!({"projectId":row["project_id"],"title":row["title"]}));
        Some(json!({"path":path,"project":project}))
    }).collect()
}

pub(super) fn scan(since: i64) -> Vec<Vec<Value>> {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let Some(home) = user_home() else {
        return Vec::new();
    };
    let codex = env_path("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
    let claude = env_path("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
    let mut files = Vec::new();
    transcripts(claude.join("projects"), since, false, &mut files);
    transcripts(codex.join("sessions"), since, true, &mut files);
    transcripts(codex.join("archived_sessions"), since, true, &mut files);
    for profile in profile_dirs("claude") {
        transcripts(profile.join(".claude/projects"), since, false, &mut files);
    }
    merge_streamed_usage(&mut files);
    files
}

pub(super) fn summarize(
    files: Vec<Vec<Value>>,
    window: &Value,
    prices: &Value,
    roots: &[Value],
) -> Result<Value, String> {
    let mut input = json!({"window":window,"prices":prices,"projectRoots":roots});
    input["scan"] = json!({"files":[]});
    input["scan"]["files"] = Value::Array(files.into_iter().map(Value::Array).collect());
    usageanalyticsstats_rs::port::build_transcript_rows(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ledger_replaces_early_counts_and_streamed_claude_uses_maxima() {
        let path = std::env::temp_dir().join(format!(
            "events-{}.jsonl",
            crate::orchestration_engine::uuid_v4()
        ));
        let line = |kind: &str, payload: Value| {
            json!({"type":kind,"payload":payload,"timestamp":"2026-01-01T00:00:00Z"}).to_string()
        };
        let usage = json!({"input_tokens":10,"cached_input_tokens":4,"output_tokens":2});
        let lines = [
            line("turn_context", json!({"model":"gpt-5","turn_id":"a"})),
            line(
                "event_msg",
                json!({"type":"token_count","info":{"last_token_usage":usage}}),
            ),
            line(
                "token_usage_record",
                json!({"response_id":"r","usage":usage}),
            ),
            "truncated".to_string(),
        ];
        fs::write(&path, lines.join("\n")).unwrap();
        let rows = read_file(&path, true).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(rows.len(), 2);
        let message = |input, output| {
            parser::claude(&json!({"type":"assistant","timestamp":"2026-01-01T00:00:00Z","message":{"id":"a","model":"claude-sonnet-4","usage":{"input_tokens":input,"output_tokens":output}}})).unwrap()
        };
        let mut files = vec![rows, vec![message(11, 1)], vec![message(0, 7)]];
        merge_streamed_usage(&mut files);
        let window = json!({"from":"2026-01-01T00:00:00Z","to":"2026-01-02T00:00:00Z"});
        let summary = summarize(files, &window, &json!({"table":{"$map":[]}}), &[]).unwrap();
        assert_eq!(
            summary["tokens"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| super::super::n(&r["tokens"]))
                .sum::<f64>(),
            30.
        );
    }

    #[test]
    fn linked_conversations_replace_only_matching_usage_and_respect_archives() {
        let home = std::env::temp_dir().join(crate::os_random::uuid_v4());
        let dir = home.join(".gemini/antigravity-cli/conversations");
        fs::create_dir_all(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join("local.db")).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE steps(idx, step_type, metadata);
            PRAGMA wal_checkpoint(TRUNCATE);
            INSERT INTO steps VALUES (1, 1, x'4a0708f80710031802');",
        )
        .unwrap();
        assert!(dir.join("local.db-wal").exists());
        let linked = json!({"conversationId":"local","provider":"antigravity",
            "origin":"agent","title":"Work","projectId":"p","tokens":400});
        let other = json!({"provider":"antigravity","conversationId":"other"});
        let scan = |tokens: &mut Vec<Value>, device, reported| {
            conversations_in([home.clone()], device, 0, i64::MAX, tokens, &reported)
        };
        let mut rows = vec![linked.clone(), other.clone(), linked.clone()];
        let files = scan(&mut rows, false, HashSet::new());
        assert_eq!(rows, [other]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].len(), 1);
        assert_eq!(files[0][0]["project"]["projectId"], "p");
        assert_eq!(files[0][0]["tokens"]["inputTokens"], 3);
        let mut rows = vec![linked.clone()];
        assert!(scan(&mut rows, true, HashSet::from(["local".into()])).is_empty());
        assert_eq!(rows, [linked]);
        let mut rows = vec![json!({"provider":"antigravity","archived":true})];
        assert!(scan(&mut rows, true, HashSet::new()).is_empty());
        rows[0]["archivedAntigravityDigest"] = json!(digest("local"));
        assert!(scan(&mut rows, true, HashSet::new()).is_empty());
        rows[0]["archivedAntigravityDigest"] = json!(digest("other"));
        assert_eq!(scan(&mut rows, true, HashSet::new()).len(), 1);
        drop(db);
        fs::remove_dir_all(home).unwrap();
    }
}
