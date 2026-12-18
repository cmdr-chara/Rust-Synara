//! Read-only usage fields from agy's local conversation databases. Field
//! numbers and model IDs follow Synara's antigravityConversationUsage.ts
//! and t3code's antigravityUsageReader (MIT, Copyright (c) T3 Tools Inc.).
use prost::Message;
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

#[derive(Message)]
struct Timestamp {
    #[prost(uint64, tag = "1")]
    seconds: u64,
    #[prost(uint64, tag = "2")]
    nanos: u64,
}

fn millis(time: Option<Timestamp>) -> Option<i64> {
    let t = time.filter(|t| t.seconds > 0)?;
    t.seconds
        .checked_mul(1000)?
        .checked_add(t.nanos / 1_000_000)?
        .try_into()
        .ok()
}

#[derive(Message)]
struct Directory {
    #[prost(string, tag = "1")]
    uri: String,
}
#[derive(Message)]
struct Workspace {
    #[prost(message, optional, tag = "1")]
    directory: Option<Directory>,
    #[prost(message, optional, tag = "2")]
    started: Option<Timestamp>,
}
#[derive(Message)]
struct Usage {
    #[prost(uint64, tag = "1")]
    model: u64,
    #[prost(uint64, tag = "2")]
    input: u64,
    #[prost(uint64, tag = "3")]
    output: u64,
    #[prost(uint64, tag = "4")]
    write: u64,
    #[prost(uint64, tag = "5")]
    read: u64,
    #[prost(uint64, tag = "9")]
    generated: u64,
    #[prost(uint64, tag = "10")]
    thinking: u64,
    #[prost(string, tag = "11")]
    response: String,
    #[prost(string, tag = "12")]
    request: String,
    #[prost(string, tag = "7")]
    legacy_id: String,
}
#[derive(Message)]
struct Retry {
    #[prost(message, optional, tag = "2")]
    usage: Option<Usage>,
}
#[derive(Message)]
struct Step {
    #[prost(message, optional, tag = "1")]
    started: Option<Timestamp>,
    #[prost(message, optional, tag = "8")]
    completed: Option<Timestamp>,
    #[prost(message, optional, tag = "9")]
    usage: Option<Usage>,
    #[prost(message, repeated, tag = "28")]
    retries: Vec<Retry>,
}
#[derive(Message)]
struct Timing {
    #[prost(message, optional, tag = "4")]
    at: Option<Timestamp>,
}
#[derive(Message)]
struct Generation {
    #[prost(uint64, tag = "3")]
    model: u64,
    #[prost(message, optional, tag = "4")]
    usage: Option<Usage>,
    #[prost(message, optional, tag = "9")]
    timing: Option<Timing>,
    #[prost(message, repeated, tag = "17")]
    retries: Vec<Retry>,
    #[prost(string, tag = "19")]
    name: String,
    #[prost(string, tag = "21")]
    display: String,
}
#[derive(Message)]
struct Metadata {
    #[prost(message, optional, tag = "1")]
    generation: Option<Generation>,
}

fn fallback_model(id: u64) -> &'static str {
    match id {
        246 => "gemini-2.5-pro",
        312 => "gemini-2.5-flash",
        313 | 329 => "gemini-2.5-flash-thinking",
        330 => "gemini-2.5-flash-lite",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b-medium",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1047 | 1084 => "gemini-3-flash-preview",
        1020 => "gemini-3.5-flash-medium",
        1021 => "gemini-3.1-flash-image",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1050 => "gemini-3.1-flash-lite",
        1071 => "gemini-3.6-flash-high",
        1072 => "gemini-3.6-flash-medium",
        1073 => "gemini-3.6-flash-low",
        1132 | 1133 => "gemini-3.5-flash-high",
        1187 => "gemini-3.5-flash-extra-low",
        1196 | 1266 => "gemini-3.6-flash",
        1298 => "gemini-3.7-flash-high",
        1299 => "gemini-3.7-flash-medium",
        1300 => "gemini-3.7-flash-low",
        1301 => "gemini-3.7-flash-tiered",
        1318 => "gemini-3.8-flash-high",
        1319 => "gemini-3.8-flash-medium",
        1320 => "gemini-3.8-flash-low",
        1322 => "gemini-3.8-flash-tiered",
        1402 => "claude-opus-5-5",
        1417 | 1418 | 1419 => "gemini-4-argon",
        1427 | 1437 => "gemini-4-carbon",
        1525 | 1526 | 1527 => "gemini-4-hydrogen",
        1532 | 1533 => "gemini-4-neon",
        1537 => "gemini-pro-orchestrator-neon",
        1667 => "gemini-pro-orchestrator",
        1669 => "gemini-4-hydrogen-orchestrator",
        1681 => "gemini-pro-orchestrator-argon",
        _ => "unknown",
    }
}

fn generation_name(generation: &Generation) -> Option<String> {
    static CONCRETE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:gemini-[0-9]|claude-(?:sonnet|opus|haiku)-[0-9]|gpt-)").unwrap()
    });
    static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\(([^)]*)\)$").unwrap());
    if CONCRETE.is_match(generation.name.trim()) {
        return Some(generation.name.trim().to_owned());
    }
    let slug = SUFFIX
        .replace(generation.display.trim(), "-$1")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    CONCRETE.is_match(&slug).then_some(slug)
}

fn rate_model(name: &str) -> &str {
    static SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:-(?:extra-low|low|medium|high|tiered|control|thinking|agent|orchestrator|trial|n|r))+$").unwrap()
    });
    match name {
        "gemini-3-flash-agent"
        | "gemini-3-flash-agent-a"
        | "gemini-3-flash-agent-b"
        | "gemini-3-flash-a"
        | "gemini-3-flash-b" => "gemini-3.5-flash",
        "gemini-3.7-flash-safety-le" => "gemini-3.7-flash",
        "gemini-pro-orchestrator-neon" => "gemini-4-neon",
        "gemini-pro-orchestrator-argon" | "gemini-pro-orchestrator-g1-pro" => "gemini-4-argon",
        "gemini-pro-orchestrator" => "gemini-4-carbon",
        _ => match SUFFIX.find(name).map_or(name, |m| &name[..m.start()]) {
            "gemini-3.1-pro" => "gemini-3.1-pro-preview",
            "gemini-3-flash" => "gemini-3-flash-preview",
            base => base,
        },
    }
}

struct Request {
    at: Option<i64>,
    model: u64,
    tokens: Value,
    key: String,
}

fn append_requests(
    rows: &mut Vec<Request>,
    at: Option<i64>,
    primary: Option<Usage>,
    retries: Vec<Retry>,
    prefix: &str,
) {
    for (index, item) in primary
        .into_iter()
        .chain(retries.into_iter().filter_map(|r| r.usage))
        .enumerate()
    {
        let output = item
            .output
            .max(item.generated.saturating_add(item.thinking));
        if item.input == 0 && output == 0 && item.read == 0 && item.write == 0 {
            continue;
        }
        let key = [item.response, item.request, item.legacy_id]
            .into_iter()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("{prefix}:{index}"));
        rows.push(Request{at,model:item.model,key,tokens:json!({"inputTokens":item.input,"outputTokens":output,"cacheReadTokens":item.read,"cacheWrite5mTokens":item.write,"cacheWrite1hTokens":0})});
    }
}

fn records(db: &Connection, id: &str, modified: i64) -> rusqlite::Result<Vec<Value>> {
    let meta = db
        .query_row(
            "SELECT data FROM trajectory_metadata_blob LIMIT 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .ok()
        .and_then(|bytes| Workspace::decode(bytes.as_slice()).ok())
        .unwrap_or_default();
    let cwd = meta
        .directory
        .and_then(|dir| reqwest::Url::parse(&dir.uri).ok()?.to_file_path().ok())
        .unwrap_or_default();
    let fallback = millis(meta.started).unwrap_or(modified);
    let mut turns = Vec::new();
    let mut requests = Vec::new();
    let mut steps = db.prepare("SELECT idx,step_type,metadata FROM steps ORDER BY rowid")?;
    let mut rows = steps.query([])?;
    while let Some(row) = rows.next()? {
        let Some(step) = row
            .get_ref(2)?
            .as_blob()
            .ok()
            .and_then(|data| Step::decode(data).ok())
        else {
            continue;
        };
        let idx: i64 = row.get(0)?;
        let at = millis(step.completed).or_else(|| millis(step.started));
        if row.get::<_, i64>(1)? == 14 {
            turns.push((idx, at, requests.len()));
        } else {
            append_requests(
                &mut requests,
                at,
                step.usage,
                step.retries,
                &format!("{id}:{idx}"),
            );
        }
    }
    let from_generations = requests.is_empty();
    let mut names = HashMap::new();
    if let Ok(mut statement) = db.prepare("SELECT idx,data FROM gen_metadata ORDER BY rowid") {
        let mut rows = statement.query([])?;
        let mut inspected = 0;
        while let Some(row) = rows.next()? {
            let Some(generation) = row
                .get_ref(1)?
                .as_blob()
                .ok()
                .and_then(|data| Metadata::decode(data).ok()?.generation)
            else {
                continue;
            };
            let model = if generation.model > 0 {
                generation.model
            } else {
                generation.usage.as_ref().map_or(0, |u| u.model)
            };
            if model > 0
                && let Some(name) = generation_name(&generation)
            {
                names.entry(model).or_insert(name);
            }
            if from_generations {
                let idx: i64 = row.get(0)?;
                append_requests(
                    &mut requests,
                    millis(generation.timing.and_then(|t| t.at)),
                    generation.usage,
                    generation.retries,
                    &format!("{id}:gen:{idx}"),
                );
            } else {
                inspected += 1;
                if inspected >= 32 || requests.iter().all(|r| names.contains_key(&r.model)) {
                    break;
                }
            }
        }
    }
    let model_of = |model: u64| {
        names
            .get(&model)
            .map_or_else(|| fallback_model(model), String::as_str)
    };
    let mut events = Vec::new();
    let mut dated: Vec<_> = requests
        .iter()
        .filter_map(|r| Some((r.at?, r.model)))
        .collect();
    dated.sort_by_key(|item| item.0);
    for (index, (idx, at, before)) in turns.iter().enumerate() {
        let model = if from_generations {
            at.and_then(|start| {
                let end = turns.get(index + 1).and_then(|t| t.1).unwrap_or(i64::MAX);
                dated
                    .get(dated.partition_point(|t| t.0 < start))
                    .filter(|t| t.0 < end)
                    .map(|t| t.1)
            })
        } else {
            requests.get(*before).map(|r| r.model)
        };
        events.push(json!({"kind":"turn","provider":"antigravity","model":model.map(model_of).unwrap_or("unknown"),"cwd":cwd,
            "timestampMs":at.unwrap_or(fallback),"dedupeKey":format!("antigravity-turn:{id}:{idx}:{index}")}));
    }
    let mut seen = HashSet::new();
    for request in requests {
        if !seen.insert(request.key.clone()) {
            continue;
        }
        let name = model_of(request.model);
        events.push(json!({"kind":"usage","provider":"antigravity","model":name,"priceModel":rate_model(name),
            "timestampMs":request.at.unwrap_or(fallback),"cwd":cwd,"reportedCostUsd":null,
            "fast":false,"failed":false,"tokens":request.tokens,"dedupeKey":format!("antigravity:{}",request.key)}));
    }
    events.sort_by_key(|row| row["timestampMs"].as_i64());
    Ok(events)
}

pub(super) fn read(path: &Path, id: &str, modified: i64) -> Option<Vec<Value>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    if path.with_extension("db-wal").exists()
        && let Ok(db) = Connection::open_with_flags(path, flags)
        && let Ok(rows) = records(&db, id, modified)
    {
        return Some(rows);
    }
    let mut uri = reqwest::Url::from_file_path(path).ok()?;
    uri.set_query(Some("immutable=1"));
    let db = Connection::open_with_flags(uri.as_str(), flags | OpenFlags::SQLITE_OPEN_URI).ok()?;
    records(&db, id, modified).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_fallback_names_turn_and_deduplicates_retries() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE steps(idx, step_type, metadata); CREATE TABLE gen_metadata(idx,data);",
        )
        .unwrap();
        let clock = || {
            Some(Timestamp {
                seconds: 1680000000,
                nanos: 0,
            })
        };
        let prompt = Step {
            started: clock(),
            ..Default::default()
        };
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [prompt.encode_to_vec()],
        )
        .unwrap();
        let usage = || {
            Some(Usage {
                model: 1016,
                read: 20,
                output: 4,
                thinking: 8,
                generated: 2,
                response: "response".into(),
                ..Default::default()
            })
        };
        let generation = Generation {
            usage: usage(),
            retries: vec![Retry { usage: usage() }],
            timing: Some(Timing { at: clock() }),
            ..Default::default()
        };
        let data = Metadata {
            generation: Some(generation),
        };
        db.execute(
            "INSERT INTO gen_metadata VALUES (2,?1)",
            [data.encode_to_vec()],
        )
        .unwrap();
        let rows = records(&db, "session", 1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["model"], "gemini-3.1-pro");
        assert_eq!(rows[1]["priceModel"], "gemini-3.1-pro-preview");
        assert_eq!(rows[1]["tokens"]["outputTokens"], 10);
        assert_eq!(rows[1]["tokens"]["cacheReadTokens"], 20);
    }
}
