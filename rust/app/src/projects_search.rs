//! `projects.prewarmSearchIndex`, `projects.searchEntries` and
//! `projects.searchLocalEntries` — workspace file search.
//!
//! The index is a cached entry list per root: `git ls-files` (tracked +
//! untracked, gitignore-aware) when the root is a worktree, otherwise a
//! breadth-first recursive walk that skips `IGNORED_DIRECTORY_NAMES`.
//! Queries are ranked fuzzy matches: case-insensitive subsequence on the
//! entry path, best score first.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::process_command::{
    CliCommandCapture, CliCommandOptions, CliOutputMode, run_command_capture_with_timeout,
};
use crate::todo::WsErr;

const QUERY_MAX: usize = 256;
const SEARCH_ENTRIES_MAX_LIMIT: usize = 200;
const SEARCH_LOCAL_MAX_LIMIT: usize = 100;
const LOCAL_DEFAULT_LIMIT: usize = 50;
const INDEX_TTL: Duration = Duration::from_secs(15);
const WORKSPACE_CACHE_MAX_KEYS: usize = 4;
const WORKSPACE_INDEX_MAX_ENTRIES: usize = 25_000;
const WORKSPACE_SCAN_READDIR_CONCURRENCY: usize = 32;
const WORKSPACE_GIT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const WORKSPACE_GIT_REV_PARSE_MAX_OUTPUT_BYTES: usize = 4_096;
const WORKSPACE_GIT_REV_PARSE_TIMEOUT: Duration = Duration::from_secs(5);
const WORKSPACE_GIT_TIMEOUT: Duration = Duration::from_secs(20);
const GIT_CHECK_IGNORE_MAX_STDIN_BYTES: usize = 256 * 1024;
const WORKSPACE_GIT_HARDENED_CONFIG_ARGS: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];
const IGNORED_DIRECTORY_NAMES: [&str; 9] = [
    ".git",
    ".convex",
    "node_modules",
    ".next",
    ".turbo",
    "dist",
    "build",
    "out",
    ".cache",
];

pub struct IndexEntry {
    pub rel: String,
    pub kind: &'static str,
}

struct Index {
    entries: Vec<IndexEntry>,
    built_at: Instant,
    truncated: bool,
}

struct InFlightBuild {
    result: Mutex<Option<Result<Arc<Index>, WsErr>>>,
    done: Condvar,
}

impl InFlightBuild {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            done: Condvar::new(),
        }
    }
}

struct CacheState {
    entries: HashMap<PathBuf, Arc<Index>>,
    order: VecDeque<PathBuf>,
    in_flight: HashMap<PathBuf, Arc<InFlightBuild>>,
    generations: HashMap<PathBuf, u64>,
}

static CACHE: LazyLock<Mutex<CacheState>> = LazyLock::new(|| {
    Mutex::new(CacheState {
        entries: HashMap::new(),
        order: VecDeque::new(),
        in_flight: HashMap::new(),
        generations: HashMap::new(),
    })
});

enum IndexLookup {
    Ready(Arc<Index>),
    Wait(Arc<InFlightBuild>),
    Build {
        in_flight: Arc<InFlightBuild>,
        generation: u64,
    },
}

fn lock_cache() -> std::sync::MutexGuard<'static, CacheState> {
    CACHE.lock().unwrap_or_else(|error| error.into_inner())
}

fn is_path_in_ignored_directory(relative_path: &str) -> bool {
    let first = relative_path.split('/').next().unwrap_or("");
    !first.is_empty() && IGNORED_DIRECTORY_NAMES.contains(&first)
}

fn to_posix_path(input: &str) -> String {
    let separator = std::path::MAIN_SEPARATOR;
    input.replace(separator, "/")
}

fn split_null_separated_paths(input: &str, truncated: bool) -> Vec<String> {
    let mut parts: Vec<String> = input.split('\0').map(str::to_string).collect();
    if truncated && parts.last().is_some_and(|last| !last.is_empty()) {
        parts.pop();
    }
    parts.retain(|value| !value.is_empty());
    parts
}

fn run_git_capture(
    root: &Path,
    args: &[&str],
    timeout: Duration,
    options: CliCommandOptions,
    stdin: Option<String>,
) -> Option<CliCommandCapture> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(root)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    run_command_capture_with_timeout(command, timeout, stdin, options).ok()
}

fn is_inside_git_work_tree(root: &Path) -> bool {
    let options = CliCommandOptions {
        max_buffer_bytes: WORKSPACE_GIT_REV_PARSE_MAX_OUTPUT_BYTES,
        output_mode: CliOutputMode::Error,
    };
    let Some(output) = run_git_capture(
        root,
        &["rev-parse", "--is-inside-work-tree"],
        WORKSPACE_GIT_REV_PARSE_TIMEOUT,
        options,
        None,
    ) else {
        return false;
    };
    !output.timed_out && output.code == 0 && output.stdout.trim() == "true"
}

/// Drop `relative_paths` that git considers ignored by any `.gitignore` rule
/// (including tracked files matching an ignore pattern), using
/// `git check-ignore --no-index -z --stdin` in bounded stdin chunks. On any
/// subprocess failure the original list is returned unfiltered.
fn filter_git_ignored_paths(root: &Path, relative_paths: Vec<String>) -> Vec<String> {
    if relative_paths.is_empty() {
        return relative_paths;
    }

    let flush = |chunk: &mut Vec<usize>,
                 chunk_bytes: &mut usize,
                 ignored: &mut HashSet<String>|
     -> bool {
        if chunk.is_empty() {
            return true;
        }
        let mut stdin = String::new();
        for &index in chunk.iter() {
            stdin.push_str(&relative_paths[index]);
            stdin.push('\0');
        }
        chunk.clear();
        *chunk_bytes = 0;

        let mut args = Vec::from(WORKSPACE_GIT_HARDENED_CONFIG_ARGS);
        args.extend(["check-ignore", "--no-index", "-z", "--stdin"]);
        let options = CliCommandOptions {
            max_buffer_bytes: WORKSPACE_GIT_MAX_OUTPUT_BYTES,
            output_mode: CliOutputMode::Truncate,
        };
        let Some(output) = run_git_capture(
            root,
            &args,
            WORKSPACE_GIT_TIMEOUT,
            options,
            Some(stdin),
        ) else {
            return false;
        };
        if output.timed_out {
            return false;
        }
        // git-check-ignore exits with 1 when no paths match.
        match output.code {
            0 | 1 => {}
            _ => return false,
        }
        for ignored_path in
            split_null_separated_paths(&output.stdout, output.stdout_truncated)
        {
            ignored.insert(ignored_path);
        }
        true
    };

    let mut ignored: HashSet<String> = HashSet::new();
    let mut chunk: Vec<usize> = Vec::new();
    let mut chunk_bytes: usize = 0;

    for (index, relative_path) in relative_paths.iter().enumerate() {
        let relative_path_bytes = relative_path.len() + 1;
        if !chunk.is_empty()
            && chunk_bytes + relative_path_bytes > GIT_CHECK_IGNORE_MAX_STDIN_BYTES
            && !flush(&mut chunk, &mut chunk_bytes, &mut ignored)
        {
            return relative_paths;
        }
        chunk.push(index);
        chunk_bytes += relative_path_bytes;
        if chunk_bytes >= GIT_CHECK_IGNORE_MAX_STDIN_BYTES
            && !flush(&mut chunk, &mut chunk_bytes, &mut ignored)
        {
            return relative_paths;
        }
    }
    if !flush(&mut chunk, &mut chunk_bytes, &mut ignored) {
        return relative_paths;
    }
    if ignored.is_empty() {
        return relative_paths;
    }
    relative_paths
        .into_iter()
        .filter(|relative_path| !ignored.contains(relative_path))
        .collect()
}

fn git_entry_list(root: &Path) -> Option<(Vec<IndexEntry>, bool)> {
    if !is_inside_git_work_tree(root) {
        return None;
    }
    let options = CliCommandOptions {
        max_buffer_bytes: WORKSPACE_GIT_MAX_OUTPUT_BYTES,
        output_mode: CliOutputMode::Truncate,
    };
    let mut list_args = Vec::from(WORKSPACE_GIT_HARDENED_CONFIG_ARGS);
    list_args.extend([
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ]);
    let listed = run_git_capture(root, &list_args, WORKSPACE_GIT_TIMEOUT, options, None)?;
    if listed.timed_out || listed.code != 0 {
        return None;
    }
    // `--cached` still lists tracked files deleted from disk but not staged
    // (an agent's plain `rm` or rename). Drop them so the index never surfaces
    // a path that opens to ENOENT.
    let mut deleted_args = Vec::from(WORKSPACE_GIT_HARDENED_CONFIG_ARGS);
    deleted_args.extend(["ls-files", "--deleted", "-z"]);
    let deleted = run_git_capture(root, &deleted_args, WORKSPACE_GIT_TIMEOUT, options, None)?;
    if deleted.timed_out || deleted.code != 0 || deleted.stdout_truncated {
        return None;
    }
    let deleted_paths: HashSet<String> =
        split_null_separated_paths(&deleted.stdout, false)
            .into_iter()
            .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut file_paths: Vec<String> = Vec::new();
    for raw in split_null_separated_paths(&listed.stdout, listed.stdout_truncated) {
        if deleted_paths.contains(&raw) {
            continue;
        }
        let path = to_posix_path(&raw);
        if path.is_empty() || is_path_in_ignored_directory(&path) {
            continue;
        }
        if seen.insert(path.clone()) {
            file_paths.push(path);
        }
    }
    let mut file_paths = filter_git_ignored_paths(root, file_paths);
    let mut directory_set: HashSet<String> = HashSet::new();
    for file_path in &file_paths {
        let segments: Vec<&str> = file_path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        for index in 1..segments.len() {
            let directory = segments[..index].join("/");
            if !is_path_in_ignored_directory(&directory) {
                directory_set.insert(directory);
            }
        }
    }
    let mut directory_entries: Vec<IndexEntry> = directory_set
        .into_iter()
        .map(|rel| IndexEntry { rel, kind: "directory" })
        .collect();
    directory_entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    file_paths.sort();
    let mut entries = directory_entries;
    entries.extend(file_paths.into_iter().map(|rel| IndexEntry {
        rel,
        kind: "file",
    }));
    let truncated = listed.stdout_truncated || entries.len() > WORKSPACE_INDEX_MAX_ENTRIES;
    entries.truncate(WORKSPACE_INDEX_MAX_ENTRIES);
    Some((entries, truncated))
}

fn scan_directory_candidates(
    root: &Path,
    dir_path: &Path,
    relative_dir: &str,
) -> Result<Vec<(PathBuf, String, bool)>, WsErr> {
    let read = match std::fs::read_dir(dir_path) {
        Ok(read) => read,
        // A vanished or unreadable child contributes no candidates.
        Err(_) if !relative_dir.is_empty() => return Ok(Vec::new()),
        // The workspace root is required: an unreadable root surfaces
        // instead of yielding a silently empty index.
        Err(error) => {
            return Err(WsErr(
                format!(
                    "Unable to scan workspace entries at '{}': {error}",
                    root.display()
                ),
                None,
            ));
        }
    };
    let mut dirents: Vec<(String, PathBuf)> = read
        .flatten()
        .map(|child| {
            (
                child.file_name().to_string_lossy().to_string(),
                child.path(),
            )
        })
        .collect();
    dirents.sort_by(|a, b| compare_directory_entry_names(&a.0, &b.0));
    let mut candidates: Vec<(PathBuf, String, bool)> = Vec::new();
    for (name, path) in dirents {
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() && !meta.is_file() {
            continue;
        }
        if meta.is_dir() && IGNORED_DIRECTORY_NAMES.contains(&name.as_str()) {
            continue;
        }
        let rel = if relative_dir.is_empty() {
            name
        } else {
            format!("{relative_dir}/{name}")
        };
        if is_path_in_ignored_directory(&rel) {
            continue;
        }
        candidates.push((path, rel, meta.is_dir()));
    }
    Ok(candidates)
}

/// Read one BFS level's directories with bounded concurrency, preserving input
/// order so the deterministic breadth-first traversal is unchanged.
fn scan_directories_with_bounded_concurrency(
    root: &Path,
    directories: Vec<(PathBuf, String)>,
) -> Vec<Result<Vec<(PathBuf, String, bool)>, WsErr>> {
    let count = directories.len();
    if count == 0 {
        return Vec::new();
    }
    let worker_count = WORKSPACE_SCAN_READDIR_CONCURRENCY.min(count);
    let next_index = AtomicUsize::new(0);
    let results_by_worker = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            handles.push(scope.spawn(|| {
                let mut local = Vec::new();
                loop {
                    let index = next_index.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    let (dir_path, relative_dir) = &directories[index];
                    local.push((
                        index,
                        scan_directory_candidates(root, dir_path, relative_dir),
                    ));
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("workspace scan worker panicked"))
            .collect::<Vec<_>>()
    });
    let mut ordered: Vec<Option<Result<Vec<(PathBuf, String, bool)>, WsErr>>> =
        (0..count).map(|_| None).collect();
    for worker_results in results_by_worker {
        for (index, result) in worker_results {
            ordered[index] = Some(result);
        }
    }
    ordered
        .into_iter()
        .map(|result| result.expect("workspace scan directory result missing"))
        .collect()
}

fn walk_entry_list(root: &Path) -> Result<(Vec<IndexEntry>, bool), WsErr> {
    let filter_gitignore = is_inside_git_work_tree(root);
    let mut entries: Vec<IndexEntry> = Vec::new();
    let mut pending: Vec<(PathBuf, String)> = vec![(root.to_path_buf(), String::new())];
    let mut truncated = false;
    while !pending.is_empty() && !truncated {
        let current_directories = std::mem::take(&mut pending);
        let mut candidates_by_directory: Vec<Vec<(PathBuf, String, bool)>> =
            Vec::with_capacity(current_directories.len());
        for result in scan_directories_with_bounded_concurrency(root, current_directories) {
            candidates_by_directory.push(result?);
        }
        let candidate_paths: Vec<String> = candidates_by_directory
            .iter()
            .flat_map(|candidates| candidates.iter().map(|(_, rel, _)| rel.clone()))
            .collect();
        let allowed: Option<HashSet<String>> = if filter_gitignore {
            Some(
                filter_git_ignored_paths(root, candidate_paths)
                    .into_iter()
                    .collect(),
            )
        } else {
            None
        };
        for candidates in candidates_by_directory {
            for (path, rel, is_dir) in candidates {
                if let Some(allowed) = &allowed {
                    if !allowed.contains(&rel) {
                        continue;
                    }
                }
                entries.push(IndexEntry {
                    rel: rel.clone(),
                    kind: if is_dir { "directory" } else { "file" },
                });
                if entries.len() >= WORKSPACE_INDEX_MAX_ENTRIES {
                    truncated = true;
                    break;
                }
                if is_dir {
                    pending.push((path, rel));
                }
            }
            if truncated {
                break;
            }
        }
    }
    Ok((entries, truncated))
}

fn compare_directory_entry_names(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| right.cmp(left))
}

fn build_index(root: &Path) -> Result<Index, WsErr> {
    let (entries, truncated) = match git_entry_list(root) {
        Some(list) => list,
        None => walk_entry_list(root)?,
    };
    Ok(Index {
        entries,
        built_at: Instant::now(),
        truncated,
    })
}

fn index_fresh(index: &Index) -> bool {
    index.built_at.elapsed() < INDEX_TTL
}

fn insert_cache_entry(state: &mut CacheState, root: PathBuf, index: Arc<Index>) {
    let existing = state.entries.contains_key(&root);
    state.entries.insert(root.clone(), index);
    if existing {
        return;
    }
    state.order.push_back(root);
    while state.entries.len() > WORKSPACE_CACHE_MAX_KEYS {
        let Some(oldest) = state.order.pop_front() else {
            break;
        };
        state.entries.remove(&oldest);
    }
}

fn lookup_or_reserve_index(root: &Path) -> IndexLookup {
    let mut state = lock_cache();
    if let Some(index) = state.entries.get(root) {
        if index_fresh(index) {
            return IndexLookup::Ready(Arc::clone(index));
        }
    }
    if let Some(in_flight) = state.in_flight.get(root) {
        return IndexLookup::Wait(Arc::clone(in_flight));
    }
    let generation = state.generations.get(root).copied().unwrap_or(0);
    let in_flight = Arc::new(InFlightBuild::new());
    state
        .in_flight
        .insert(root.to_path_buf(), Arc::clone(&in_flight));
    IndexLookup::Build {
        in_flight,
        generation,
    }
}

fn wait_for_in_flight(in_flight: Arc<InFlightBuild>) -> Result<Arc<Index>, WsErr> {
    let mut guard = in_flight
        .result
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    loop {
        if let Some(result) = guard.as_ref() {
            return match result {
                Ok(index) => Ok(Arc::clone(index)),
                Err(error) => Err(WsErr(error.0.clone(), error.1)),
            };
        }
        guard = in_flight
            .done
            .wait(guard)
            .unwrap_or_else(|error| error.into_inner());
    }
}

fn finish_in_flight_build(
    root: &Path,
    in_flight: &Arc<InFlightBuild>,
    generation: u64,
    result: Result<Index, WsErr>,
) -> Result<Arc<Index>, WsErr> {
    let shared = result.map(Arc::new);
    {
        let mut state = lock_cache();
        if let Ok(index) = &shared {
            if state.generations.get(root).copied().unwrap_or(0) == generation {
                insert_cache_entry(&mut state, root.to_path_buf(), Arc::clone(index));
            }
        }
        if state
            .in_flight
            .get(root)
            .is_some_and(|current| Arc::ptr_eq(current, in_flight))
        {
            state.in_flight.remove(root);
        }
    }
    let published = match &shared {
        Ok(index) => Ok(Arc::clone(index)),
        Err(error) => Err(WsErr(error.0.clone(), error.1)),
    };
    {
        let mut slot = in_flight
            .result
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *slot = Some(published);
    }
    in_flight.done.notify_all();
    shared
}

fn get_workspace_index(root: &Path) -> Result<Arc<Index>, WsErr> {
    match lookup_or_reserve_index(root) {
        IndexLookup::Ready(index) => Ok(index),
        IndexLookup::Wait(in_flight) => wait_for_in_flight(in_flight),
        IndexLookup::Build {
            in_flight,
            generation,
        } => {
            let result = build_index(root);
            finish_in_flight_build(root, &in_flight, generation, result)
        }
    }
}

pub(crate) fn clear_workspace_index_cache(root: &Path) {
    let mut state = lock_cache();
    if state.entries.remove(root).is_some() {
        state.order.retain(|key| key != root);
    }
    state.in_flight.remove(root);
    let generation = state.generations.entry(root.to_path_buf()).or_insert(0);
    *generation += 1;
}

/// The index entries for `root`, building or refreshing the cache entry.
/// Index-build failures (an unreadable workspace root) return an empty list
/// here so the infallible file-reference/content callers keep their existing
/// shape; the search RPCs use the fallible path below.
pub fn index_entries(root: &Path) -> Vec<IndexEntry> {
    let Ok(index) = get_workspace_index(root) else {
        return Vec::new();
    };
    index
        .entries
        .iter()
        .map(|entry| IndexEntry {
            rel: entry.rel.clone(),
            kind: entry.kind,
        })
        .collect()
}

/// Rank a query against a candidate path: `Some(score)` when every query
/// character appears in order (case-insensitive subsequence); lower is better.
/// Contiguous and earlier matches outrank scattered and late ones.
fn fuzzy_score(query: &[char], candidate: &[char]) -> Option<u64> {
    let mut score: u64 = 0;
    let mut qi = 0;
    for (ci, &c) in candidate.iter().enumerate() {
        if qi < query.len() && c == query[qi] {
            score += (ci as u64) * 4;
            qi += 1;
        }
    }
    if qi < query.len() {
        return None;
    }
    Some(score + candidate.len() as u64)
}

fn norm_chars(s: &str) -> Vec<char> {
    s.to_lowercase().chars().collect()
}

fn validated_query(payload: &Value, min_len: usize) -> Result<String, WsErr> {
    let query = payload
        .get("query")
        .and_then(|v| v.as_str())
        .filter(|s| s.trim().len() >= min_len && s.len() <= QUERY_MAX)
        .ok_or_else(|| {
            WsErr(
                format!("query must be a string between {min_len} and {QUERY_MAX} characters"),
                Some("VALIDATION"),
            )
        })?;
    Ok(query.trim().to_string())
}

fn required_cwd(payload: &Value) -> Result<PathBuf, WsErr> {
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| WsErr("cwd is required".to_string(), Some("VALIDATION")))?;
    Ok(PathBuf::from(cwd))
}

fn search_ranked(
    root: &Path,
    query: &str,
) -> Result<(Vec<(u64, String, &'static str)>, bool), WsErr> {
    let index = get_workspace_index(root)?;
    let query_chars = norm_chars(query);
    let mut scored: Vec<(u64, String, &'static str)> = index
        .entries
        .iter()
        .filter_map(|e| {
            fuzzy_score(&query_chars, &norm_chars(&e.rel))
                .map(|score| (score, e.rel.clone(), e.kind))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((scored, index.truncated))
}

pub fn prewarm_search_index(payload: &Value) -> Result<Value, WsErr> {
    let root = required_cwd(payload)?;
    if let IndexLookup::Build {
        in_flight,
        generation,
    } = lookup_or_reserve_index(&root)
    {
        let root_clone = root.clone();
        std::thread::spawn(move || {
            let result = build_index(&root_clone);
            let _ = finish_in_flight_build(&root_clone, &in_flight, generation, result);
        });
    }
    Ok(json!({ "started": true }))
}

pub fn search_entries(payload: &Value) -> Result<Value, WsErr> {
    let root = required_cwd(payload)?;
    let query = validated_query(payload, 1)?;
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .filter(|l| *l >= 1 && *l <= SEARCH_ENTRIES_MAX_LIMIT as u64)
        .ok_or_else(|| {
            WsErr(
                format!("limit must be an integer between 1 and {SEARCH_ENTRIES_MAX_LIMIT}"),
                Some("VALIDATION"),
            )
        })? as usize;
    let kind_filter = match payload.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s == "file" || s == "directory" => Some(s.clone()),
        Some(_) => {
            return Err(WsErr(
                "kind must be \"file\" or \"directory\"".to_string(),
                Some("VALIDATION"),
            ));
        }
    };
    if !root.is_dir() {
        return Err(WsErr(
            format!("No such directory: {}", root.display()),
            Some("FS_BROWSE_FAILED"),
        ));
    }
    let (scored, index_truncated) = search_ranked(&root, &query)?;
    let filtered: Vec<Value> = scored
        .iter()
        .filter(|(_, _, kind)| kind_filter.as_deref().map(|k| k == *kind).unwrap_or(true))
        .take(limit + 1)
        .map(|(_, rel, kind)| {
            let parent = Path::new(rel).parent().map(|p| p.to_string_lossy());
            let mut entry = json!({ "path": rel, "kind": kind });
            if let Some(parent) = parent {
                if !parent.is_empty() {
                    entry["parentPath"] = json!(parent);
                }
            }
            entry
        })
        .collect();
    let truncated = index_truncated || filtered.len() > limit;
    let entries: Vec<Value> = filtered.into_iter().take(limit).collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

pub fn search_local_entries(payload: &Value) -> Result<Value, WsErr> {
    let root = payload
        .get("rootPath")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| WsErr("rootPath is required".to_string(), Some("VALIDATION")))?;
    let query = validated_query(payload, 1)?;
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .filter(|l| *l >= 1 && *l <= SEARCH_LOCAL_MAX_LIMIT as u64)
        .map(|l| l as usize)
        .unwrap_or(LOCAL_DEFAULT_LIMIT);
    let include_files = payload
        .get("includeFiles")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if !root.is_dir() {
        return Err(WsErr(
            format!("No such directory: {}", root.display()),
            Some("FS_BROWSE_FAILED"),
        ));
    }
    // Upstream local search walks the root directly and skips unreadable
    // directories, so an unreadable root yields no matches rather than an error.
    let (scored, index_truncated) =
        search_ranked(&root, &query).unwrap_or_else(|_| (Vec::new(), false));
    let filtered: Vec<Value> = scored
        .iter()
        .filter(|(_, _, kind)| include_files || *kind == "directory")
        .take(limit + 1)
        .map(|(_, rel, kind)| {
            let abs = root.join(rel);
            let name = Path::new(rel)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.clone());
            let mut entry = json!({
                "path": abs.to_string_lossy(),
                "name": name,
                "kind": kind,
            });
            if let Some(parent) = abs.parent() {
                entry["parentPath"] = json!(parent.to_string_lossy());
            }
            entry
        })
        .collect();
    let truncated = index_truncated || filtered.len() > limit;
    let entries: Vec<Value> = filtered.into_iter().take(limit).collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "synara-search-{label}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_file(root: &Path, rel: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, "contents").expect("write file");
    }

    fn run_git(root: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[test]
    fn split_null_paths_drops_partial_tail_when_truncated() {
        assert_eq!(
            split_null_separated_paths("src/a\0src/b", true),
            vec!["src/a".to_string()]
        );
        assert_eq!(
            split_null_separated_paths("src/a\0src/b\0", true),
            vec!["src/a".to_string(), "src/b".to_string()]
        );
        assert_eq!(
            split_null_separated_paths("src/a\0src/b", false),
            vec!["src/a".to_string(), "src/b".to_string()]
        );
    }

    #[test]
    fn git_preflight_requires_work_tree() {
        let dir = temp_dir("preflight");
        write_file(&dir, "src/keep.ts");
        assert!(!is_inside_git_work_tree(&dir));
        assert!(git_entry_list(&dir).is_none());
        if !run_git(&dir, &["init", "-q"]) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        assert!(is_inside_git_work_tree(&dir));
        assert!(is_inside_git_work_tree(&dir.join("src")));
        assert!(git_entry_list(&dir).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn git_index_excludes_ignored_directory_names() {
        let dir = temp_dir("ignored-dirs");
        write_file(&dir, "src/keep.ts");
        write_file(&dir, ".convex/data.json");
        write_file(&dir, "node_modules/pkg/index.js");
        write_file(&dir, "dist/bundle.js");
        write_file(&dir, "build/out.js");
        write_file(&dir, "out/app.js");
        write_file(&dir, "src/dist/nested.ts");
        if !run_git(&dir, &["init", "-q"]) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        if !run_git(
            &dir,
            &[
                "add",
                "-f",
                "src/keep.ts",
                ".convex/data.json",
                "node_modules/pkg/index.js",
                "dist/bundle.js",
                "build/out.js",
                "out/app.js",
                "src/dist/nested.ts",
            ],
        ) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let (entries, truncated) = git_entry_list(&dir).expect("git index");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        assert!(rels.contains(&"src/keep.ts"));
        assert!(rels.contains(&"src"));
        assert!(rels.contains(&"src/dist/nested.ts"));
        assert!(!rels.iter().any(|rel| rel.starts_with(".convex/")));
        assert!(!rels.iter().any(|rel| rel.starts_with("node_modules/")));
        assert!(!rels
            .iter()
            .any(|rel| *rel == "dist" || rel.starts_with("dist/")));
        assert!(!rels
            .iter()
            .any(|rel| *rel == "build" || rel.starts_with("build/")));
        assert!(!rels.iter().any(|rel| *rel == "out" || rel.starts_with("out/")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_git_walk_skips_ignored_directory_names() {
        let dir = temp_dir("walk-ignored");
        write_file(&dir, "src/keep.ts");
        write_file(&dir, "dist/bundle.js");
        let (entries, truncated) = walk_entry_list(&dir).expect("walk");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        assert!(rels.contains(&"src/keep.ts"));
        assert!(!rels.iter().any(|rel| *rel == "dist" || rel.starts_with("dist/")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_git_walk_orders_candidates_breadth_first() {
        let dir = temp_dir("walk-order");
        write_file(&dir, "root.txt");
        write_file(&dir, "a/a.txt");
        write_file(&dir, "a/z.txt");
        write_file(&dir, "b/b.txt");
        let (entries, truncated) = walk_entry_list(&dir).expect("walk");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        assert_eq!(
            rels,
            vec!["a", "b", "root.txt", "a/a.txt", "a/z.txt", "b/b.txt"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_git_walk_bounded_concurrency_preserves_breadth_first_order() {
        let dir = temp_dir("walk-concurrent-order");
        let directory_count = WORKSPACE_SCAN_READDIR_CONCURRENCY + 8;
        for index in 0..directory_count {
            write_file(&dir, &format!("dir{index:02}/file.txt"));
        }
        let (entries, truncated) = walk_entry_list(&dir).expect("walk");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        let mut expected: Vec<String> = (0..directory_count)
            .map(|index| format!("dir{index:02}"))
            .collect();
        expected.extend(
            (0..directory_count).map(|index| format!("dir{index:02}/file.txt")),
        );
        assert_eq!(rels, expected);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn non_git_walk_includes_non_ignored_dot_directories() {
        let dir = temp_dir("walk-dotdirs");
        write_file(&dir, ".github/workflows/ci.yml");
        write_file(&dir, ".env");
        write_file(&dir, ".cache/data.bin");
        write_file(&dir, ".git/HEAD");
        write_file(&dir, "src/keep.ts");
        let (entries, truncated) = walk_entry_list(&dir).expect("walk");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        assert!(rels.contains(&".github"));
        assert!(rels.contains(&".github/workflows"));
        assert!(rels.contains(&".github/workflows/ci.yml"));
        assert!(rels.contains(&".env"));
        assert!(rels.contains(&"src/keep.ts"));
        assert!(!rels
            .iter()
            .any(|rel| *rel == ".cache" || rel.starts_with(".cache/")));
        assert!(!rels.iter().any(|rel| *rel == ".git" || rel.starts_with(".git/")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn walk_reports_root_read_failure() {
        let dir = temp_dir("walk-root-failure");
        std::fs::remove_dir_all(&dir).expect("remove temp dir");
        let error = match walk_entry_list(&dir) {
            Ok(_) => panic!("expected root read failure"),
            Err(error) => error,
        };
        assert!(
            error
                .0
                .starts_with(&format!("Unable to scan workspace entries at '{}':", dir.display())),
            "unexpected error: {}",
            error.0
        );
        assert_eq!(error.1, None);
    }

    #[test]
    fn git_worktree_walk_filters_gitignore_rules() {
        let dir = temp_dir("walk-gitignore");
        std::fs::write(dir.join(".gitignore"), "*.log\nignored-dir/\n").expect("write gitignore");
        std::fs::create_dir_all(dir.join("src")).expect("create src");
        std::fs::write(dir.join("src/.gitignore"), "generated.ts\n")
            .expect("write nested gitignore");
        write_file(&dir, "src/keep.ts");
        write_file(&dir, "tracked.log");
        write_file(&dir, "ignored-dir/data.json");
        write_file(&dir, "src/generated.ts");
        write_file(&dir, "docs/readme.md");
        if !run_git(&dir, &["init", "-q"]) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let (entries, truncated) = walk_entry_list(&dir).expect("walk");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        assert!(rels.contains(&".gitignore"));
        assert!(rels.contains(&"src"));
        assert!(rels.contains(&"src/.gitignore"));
        assert!(rels.contains(&"src/keep.ts"));
        assert!(rels.contains(&"docs/readme.md"));
        assert!(!rels.contains(&"tracked.log"));
        assert!(!rels.contains(&"src/generated.ts"));
        assert!(!rels
            .iter()
            .any(|rel| *rel == "ignored-dir" || rel.starts_with("ignored-dir/")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn git_index_filters_arbitrary_gitignore_rules() {
        let dir = temp_dir("gitignore-rules");
        std::fs::write(dir.join(".gitignore"), "*.log\nignored-dir/\n").expect("write gitignore");
        write_file(&dir, "src/.gitignore");
        std::fs::write(dir.join("src/.gitignore"), "generated.ts\n").expect("write nested gitignore");
        write_file(&dir, "src/keep.ts");
        write_file(&dir, "tracked.log");
        write_file(&dir, "ignored-dir/tracked.txt");
        write_file(&dir, "src/generated.ts");
        if !run_git(&dir, &["init", "-q"]) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        if !run_git(
            &dir,
            &[
                "add",
                "-f",
                ".gitignore",
                "src/.gitignore",
                "src/keep.ts",
                "tracked.log",
                "ignored-dir/tracked.txt",
                "src/generated.ts",
            ],
        ) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let (entries, truncated) = git_entry_list(&dir).expect("git index");
        let rels: Vec<&str> = entries.iter().map(|entry| entry.rel.as_str()).collect();
        assert!(!truncated);
        assert!(rels.contains(&"src/keep.ts"));
        assert!(rels.contains(&"src"));
        assert!(rels.contains(&".gitignore"));
        assert!(rels.contains(&"src/.gitignore"));
        assert!(!rels.contains(&"tracked.log"));
        assert!(!rels.contains(&"src/generated.ts"));
        assert!(!rels
            .iter()
            .any(|rel| *rel == "ignored-dir" || rel.starts_with("ignored-dir/")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn filter_git_ignored_paths_chunks_large_stdin() {
        let dir = temp_dir("gitignore-chunk");
        std::fs::write(dir.join(".gitignore"), "ignored/\n").expect("write gitignore");
        if !run_git(&dir, &["init", "-q"]) {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let mut paths: Vec<String> = (0..5000)
            .map(|index| format!("ignored/{index:05}/{}.ts", "x".repeat(80)))
            .collect();
        paths.push("src/keep.ts".to_string());
        paths.push("docs/readme.md".to_string());
        let total_bytes: usize = paths.iter().map(|path| path.len() + 1).sum();
        assert!(total_bytes > GIT_CHECK_IGNORE_MAX_STDIN_BYTES);
        let filtered = filter_git_ignored_paths(&dir, paths);
        assert_eq!(
            filtered,
            vec!["src/keep.ts".to_string(), "docs/readme.md".to_string()]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    fn test_index(built_at: Instant) -> Arc<Index> {
        Arc::new(Index {
            entries: Vec::new(),
            built_at,
            truncated: false,
        })
    }

    fn test_cache_state() -> CacheState {
        CacheState {
            entries: HashMap::new(),
            order: VecDeque::new(),
            in_flight: HashMap::new(),
            generations: HashMap::new(),
        }
    }

    #[test]
    fn cache_evicts_oldest_key_beyond_max_entries() {
        let mut state = test_cache_state();
        let roots: Vec<PathBuf> = (0..WORKSPACE_CACHE_MAX_KEYS + 1)
            .map(|index| PathBuf::from(format!("root-{index}")))
            .collect();
        for (index, root) in roots.iter().enumerate() {
            insert_cache_entry(&mut state, root.clone(), test_index(Instant::now()));
            if index == 0 {
                // Re-inserting an existing key must not refresh its age.
                insert_cache_entry(&mut state, root.clone(), test_index(Instant::now()));
            }
        }
        assert_eq!(state.entries.len(), WORKSPACE_CACHE_MAX_KEYS);
        assert_eq!(state.order.len(), WORKSPACE_CACHE_MAX_KEYS);
        assert!(!state.entries.contains_key(&roots[0]));
        for root in &roots[1..] {
            assert!(state.entries.contains_key(root));
        }
    }

    #[test]
    fn stale_cache_entries_are_not_fresh() {
        let fresh = Index {
            entries: Vec::new(),
            built_at: Instant::now(),
            truncated: false,
        };
        assert!(index_fresh(&fresh));
        let stale = Index {
            entries: Vec::new(),
            built_at: Instant::now() - INDEX_TTL - Duration::from_millis(1),
            truncated: false,
        };
        assert!(!index_fresh(&stale));
    }

    #[test]
    fn in_flight_build_is_shared_and_then_cached() {
        let root = temp_dir("cache-share");
        let lookup = lookup_or_reserve_index(&root);
        let IndexLookup::Build {
            in_flight,
            generation,
        } = lookup
        else {
            panic!("expected initial build reservation");
        };
        let IndexLookup::Wait(waiting) = lookup_or_reserve_index(&root) else {
            panic!("expected shared in-flight build");
        };
        assert!(Arc::ptr_eq(&in_flight, &waiting));

        let built = Index {
            entries: Vec::new(),
            built_at: Instant::now(),
            truncated: false,
        };
        let finished = finish_in_flight_build(&root, &in_flight, generation, Ok(built))
            .expect("build result");
        let IndexLookup::Ready(cached) = lookup_or_reserve_index(&root) else {
            panic!("expected cached index after build");
        };
        assert!(Arc::ptr_eq(&finished, &cached));
        clear_workspace_index_cache(&root);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn build_started_before_invalidation_does_not_repopulate_cache() {
        let root = temp_dir("cache-invalidate");
        clear_workspace_index_cache(&root);
        let IndexLookup::Build {
            in_flight,
            generation,
        } = lookup_or_reserve_index(&root)
        else {
            panic!("expected initial build reservation");
        };
        clear_workspace_index_cache(&root);
        let built = Index {
            entries: Vec::new(),
            built_at: Instant::now(),
            truncated: false,
        };
        let _ = finish_in_flight_build(&root, &in_flight, generation, Ok(built))
            .expect("stale build still returns");
        assert!(lock_cache().entries.get(&root).is_none());
        assert!(matches!(
            lookup_or_reserve_index(&root),
            IndexLookup::Build { .. }
        ));
        clear_workspace_index_cache(&root);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prewarm_reports_started_for_fresh_cache() {
        let root = temp_dir("prewarm-fresh");
        clear_workspace_index_cache(&root);
        let mut cache = lock_cache();
        insert_cache_entry(&mut cache, root.clone(), test_index(Instant::now()));
        drop(cache);
        let result = prewarm_search_index(&json!({ "cwd": root })).expect("prewarm result");
        assert_eq!(result, json!({ "started": true }));
        clear_workspace_index_cache(&root);
        std::fs::remove_dir_all(&root).ok();
    }
}
