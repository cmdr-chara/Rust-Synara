//! `projects.prewarmSearchIndex`, `projects.searchEntries` and
//! `projects.searchLocalEntries` — workspace file search.
//!
//! The index is a cached entry list per root: `git ls-files` (tracked +
//! untracked, gitignore-aware) when the root is a worktree, otherwise a
//! breadth-first recursive walk that skips `IGNORED_DIRECTORY_NAMES`.
//! Queries rank name matches ahead of ancestry-only matches, with shallow
//! entries winning score ties. Local filesystem search keeps its own walk and
//! dotfile normalizer.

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
const LOCAL_SEARCH_MAX_DEPTH: usize = 6;
const LOCAL_SEARCH_TIME_BUDGET: Duration = Duration::from_millis(600);
const LOCAL_SEARCH_READDIR_CONCURRENCY: usize = 16;
const LOCAL_SEARCH_IGNORED_DIRECTORY_NAMES: [&str; 26] = [
    ".git",
    ".hg",
    ".svn",
    ".DS_Store",
    ".Trash",
    "node_modules",
    ".next",
    ".turbo",
    ".cache",
    ".convex",
    ".pnpm-store",
    ".yarn",
    ".gradle",
    ".m2",
    ".nuget",
    ".bundle",
    "Library",
    "Pods",
    "dist",
    "build",
    "out",
    "target",
    "vendor",
    "__pycache__",
    ".venv",
    "venv",
];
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
    dirents.sort_by(|a, b| localeish_compare(&a.0, &b.0));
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

fn localeish_compare(left: &str, right: &str) -> std::cmp::Ordering {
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

fn normalize_workspace_entry_search_query(input: &str) -> String {
    input
        .trim()
        .trim_start_matches(|c| matches!(c, '@' | '.' | '/'))
        .to_lowercase()
}

fn normalize_local_search_query(input: &str) -> String {
    let mut query = input.trim();
    while let Some(rest) = query
        .strip_prefix("./")
        .or_else(|| query.strip_prefix('@'))
        .or_else(|| query.strip_prefix('/'))
    {
        query = rest;
    }
    query.to_lowercase()
}

fn basename_of(input: &str) -> &str {
    match input.rfind('/') {
        Some(index) => &input[index + 1..],
        None => input,
    }
}

fn parent_path_of(input: &str) -> Option<&str> {
    input.rfind('/').map(|index| &input[..index])
}

fn score_subsequence_match(value: &str, query: &str) -> Option<u64> {
    if query.is_empty() {
        return Some(0);
    }
    let value_chars: Vec<char> = value.chars().collect();
    let query_chars: Vec<char> = query.chars().collect();
    let mut query_index = 0usize;
    let mut first_match_index: Option<usize> = None;
    let mut previous_match_index: Option<usize> = None;
    let mut gap_penalty = 0usize;
    for (value_index, &value_char) in value_chars.iter().enumerate() {
        if value_char != query_chars[query_index] {
            continue;
        }
        if first_match_index.is_none() {
            first_match_index = Some(value_index);
        }
        if let Some(previous_index) = previous_match_index {
            gap_penalty += value_index - previous_index - 1;
        }
        previous_match_index = Some(value_index);
        query_index += 1;
        if query_index == query_chars.len() {
            let first_index = first_match_index.unwrap_or(value_index);
            let span_penalty = value_index - first_index + 1 - query_chars.len();
            let length_penalty = 64usize.min(value_chars.len() - query_chars.len());
            let score = first_index * 2 + gap_penalty * 3 + span_penalty + length_penalty;
            return Some(score as u64);
        }
    }
    None
}

fn score_entry(normalized_path: &str, kind: &str, query: &str, slash_query: &str) -> Option<u64> {
    if query.is_empty() {
        return Some(if kind == "directory" { 0 } else { 1 });
    }
    let normalized_name = basename_of(normalized_path);
    if normalized_name == query {
        return Some(0);
    }
    if normalized_path == query {
        return Some(1);
    }
    if normalized_name.starts_with(query) {
        return Some(2);
    }
    if normalized_name.contains(query) {
        return Some(3);
    }
    if let Some(score) = score_subsequence_match(normalized_name, query) {
        return Some(100 + score);
    }
    if normalized_path.starts_with(query) {
        return Some(1000);
    }
    if !slash_query.is_empty() && normalized_path.contains(slash_query) {
        return Some(1001);
    }
    if normalized_path.contains(query) {
        return Some(1002);
    }
    if let Some(score) = score_subsequence_match(normalized_path, query) {
        return Some(1100 + score);
    }
    None
}

fn score_local_name(name: &str, query: &str) -> Option<u64> {
    let normalized_name = name.to_lowercase();
    if normalized_name == query {
        return Some(0);
    }
    if normalized_name.starts_with(query) {
        return Some(2);
    }
    if normalized_name.contains(query) {
        return Some(5);
    }
    score_subsequence_match(&normalized_name, query).map(|score| 100 + score)
}

fn validated_query(payload: &Value, min_len: usize) -> Result<String, WsErr> {
    let trimmed = payload
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    // Upstream contracts apply trim before the max-length check and measure
    // length in JS UTF-16 code units, not UTF-8 bytes.
    let code_unit_len = trimmed.encode_utf16().count();
    if code_unit_len < min_len || code_unit_len > QUERY_MAX {
        return Err(WsErr(
            format!("query must be a string between {min_len} and {QUERY_MAX} characters"),
            Some("VALIDATION"),
        ));
    }
    Ok(trimmed.to_string())
}

fn required_cwd(payload: &Value) -> Result<PathBuf, WsErr> {
    let cwd = payload
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| WsErr("cwd is required".to_string(), Some("VALIDATION")))?;
    Ok(PathBuf::from(cwd))
}

struct RankedWorkspaceEntry {
    path: String,
    kind: &'static str,
    depth: usize,
    score: u64,
}

fn compare_ranked_workspace_entries(
    left: &RankedWorkspaceEntry,
    right: &RankedWorkspaceEntry,
) -> std::cmp::Ordering {
    left.score
        .cmp(&right.score)
        .then_with(|| left.depth.cmp(&right.depth))
        .then_with(|| localeish_compare(&left.path, &right.path))
}

fn insert_ranked_workspace_entry(
    ranked: &mut Vec<RankedWorkspaceEntry>,
    candidate: RankedWorkspaceEntry,
    limit: usize,
) {
    if limit == 0 {
        return;
    }
    if ranked.len() >= limit {
        let worst = &ranked[limit - 1];
        if candidate.score > worst.score {
            return;
        }
        if candidate.score == worst.score {
            if candidate.depth > worst.depth {
                return;
            }
            if candidate.depth == worst.depth
                && localeish_compare(&candidate.path, &worst.path) != std::cmp::Ordering::Less
            {
                return;
            }
        }
    }
    let mut low = 0usize;
    let mut high = ranked.len();
    while low < high {
        let middle = low + (high - low) / 2;
        if compare_ranked_workspace_entries(&candidate, &ranked[middle])
            == std::cmp::Ordering::Less
        {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    if ranked.len() < limit {
        ranked.insert(low, candidate);
        return;
    }
    if low >= limit {
        return;
    }
    ranked.insert(low, candidate);
    ranked.pop();
}

fn search_ranked(
    root: &Path,
    query: &str,
    kind_filter: Option<&str>,
    limit: usize,
) -> Result<(Vec<RankedWorkspaceEntry>, bool), WsErr> {
    let index = get_workspace_index(root)?;
    let normalized_query = normalize_workspace_entry_search_query(query);
    let slash_query = if normalized_query.is_empty() {
        String::new()
    } else {
        format!("/{normalized_query}")
    };
    let mut ranked: Vec<RankedWorkspaceEntry> = Vec::new();
    let mut matched_entry_count = 0usize;
    for entry in &index.entries {
        if kind_filter.is_some_and(|kind| entry.kind != kind) {
            continue;
        }
        let normalized_path = entry.rel.to_lowercase();
        let Some(score) = score_entry(
            &normalized_path,
            entry.kind,
            &normalized_query,
            &slash_query,
        ) else {
            continue;
        };
        matched_entry_count += 1;
        let depth = 1 + normalized_path.matches('/').count();
        insert_ranked_workspace_entry(
            &mut ranked,
            RankedWorkspaceEntry {
                path: entry.rel.clone(),
                kind: entry.kind,
                depth,
                score,
            },
            limit,
        );
    }
    Ok((ranked, index.truncated || matched_entry_count > limit))
}

struct RankedLocalSearchEntry {
    path: String,
    parent_path: String,
    name: String,
    kind: &'static str,
    score: u64,
}

fn compare_ranked_local_search_entries(
    left: &RankedLocalSearchEntry,
    right: &RankedLocalSearchEntry,
) -> std::cmp::Ordering {
    left.score
        .cmp(&right.score)
        .then_with(|| localeish_compare(&left.path, &right.path))
}

fn insert_ranked_local_entry(
    ranked: &mut Vec<RankedLocalSearchEntry>,
    candidate: RankedLocalSearchEntry,
    limit: usize,
) {
    if limit == 0 {
        return;
    }
    let mut low = 0usize;
    let mut high = ranked.len();
    while low < high {
        let middle = low + (high - low) / 2;
        if compare_ranked_local_search_entries(&candidate, &ranked[middle])
            == std::cmp::Ordering::Less
        {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    if ranked.len() < limit {
        ranked.insert(low, candidate);
        return;
    }
    if low >= limit {
        return;
    }
    ranked.insert(low, candidate);
    ranked.pop();
}

struct LocalDirectoryScan {
    ranked: Vec<RankedLocalSearchEntry>,
    next_directories: Vec<(PathBuf, usize)>,
}

fn scan_local_directory(
    absolute_path: &Path,
    depth: usize,
    query: &str,
    include_files: bool,
    include_dotfiles: bool,
    limit: usize,
) -> LocalDirectoryScan {
    let mut result = LocalDirectoryScan {
        ranked: Vec::new(),
        next_directories: Vec::new(),
    };
    let Ok(read) = std::fs::read_dir(absolute_path) else {
        return result;
    };
    let parent_path = absolute_path.to_string_lossy().to_string();
    for child in read.flatten() {
        let name = child.file_name().to_string_lossy().to_string();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        if LOCAL_SEARCH_IGNORED_DIRECTORY_NAMES.contains(&name.as_str()) {
            continue;
        }
        if !include_dotfiles && name.starts_with('.') {
            continue;
        }
        let child_path = absolute_path.join(&name);
        let Ok(meta) = std::fs::symlink_metadata(&child_path) else {
            continue;
        };
        let is_directory = meta.is_dir();
        let is_file = meta.is_file();
        if !is_directory && !is_file {
            continue;
        }
        if !include_files && !is_directory {
            continue;
        }
        if let Some(score) = score_local_name(&name, query) {
            insert_ranked_local_entry(
                &mut result.ranked,
                RankedLocalSearchEntry {
                    path: child_path.to_string_lossy().to_string(),
                    parent_path: parent_path.clone(),
                    name,
                    kind: if is_directory { "directory" } else { "file" },
                    score,
                },
                limit,
            );
        }
        if is_directory && depth + 1 < LOCAL_SEARCH_MAX_DEPTH {
            result.next_directories.push((child_path, depth + 1));
        }
    }
    result
}

fn scan_local_directories_with_bounded_concurrency(
    directories: Vec<(PathBuf, usize)>,
    query: &str,
    include_files: bool,
    include_dotfiles: bool,
    limit: usize,
    deadline: Instant,
) -> Vec<LocalDirectoryScan> {
    let count = directories.len();
    if count == 0 {
        return Vec::new();
    }
    let worker_count = LOCAL_SEARCH_READDIR_CONCURRENCY.min(count);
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
                    let (absolute_path, depth) = &directories[index];
                    let result = if Instant::now() > deadline {
                        LocalDirectoryScan {
                            ranked: Vec::new(),
                            next_directories: Vec::new(),
                        }
                    } else {
                        scan_local_directory(
                            absolute_path,
                            *depth,
                            query,
                            include_files,
                            include_dotfiles,
                            limit,
                        )
                    };
                    local.push((index, result));
                }
                local
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("local search worker panicked"))
            .collect::<Vec<_>>()
    });
    let mut ordered: Vec<Option<LocalDirectoryScan>> = (0..count).map(|_| None).collect();
    for worker_results in results_by_worker {
        for (index, result) in worker_results {
            ordered[index] = Some(result);
        }
    }
    ordered
        .into_iter()
        .map(|result| result.expect("local search directory result missing"))
        .collect()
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
        None => None,
        Some(Value::String(s)) if s == "file" || s == "directory" => Some(s.clone()),
        Some(_) => {
            return Err(WsErr(
                "kind must be \"file\" or \"directory\"".to_string(),
                Some("VALIDATION"),
            ));
        }
    };
    let (ranked, truncated) = search_ranked(&root, &query, kind_filter.as_deref(), limit)?;
    let entries: Vec<Value> = ranked
        .into_iter()
        .map(|candidate| {
            let parent = parent_path_of(&candidate.path).map(str::to_string);
            let mut entry = json!({ "path": candidate.path, "kind": candidate.kind });
            if let Some(parent) = parent {
                entry["parentPath"] = json!(parent);
            }
            entry
        })
        .collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

pub fn search_local_entries(payload: &Value) -> Result<Value, WsErr> {
    let root = payload
        .get("rootPath")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| WsErr("rootPath is required".to_string(), Some("VALIDATION")))?;
    let query = validated_query(payload, 1)?;
    let limit = match payload.get("limit") {
        None => LOCAL_DEFAULT_LIMIT,
        Some(value) => {
            let raw = value
                .as_u64()
                .filter(|l| *l >= 1 && *l <= SEARCH_LOCAL_MAX_LIMIT as u64)
                .ok_or_else(|| {
                    WsErr(
                        format!(
                            "limit must be an integer between 1 and {SEARCH_LOCAL_MAX_LIMIT}"
                        ),
                        Some("VALIDATION"),
                    )
                })?;
            (raw as usize).min(LOCAL_DEFAULT_LIMIT)
        }
    };
    let include_files = match payload.get("includeFiles") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(WsErr(
                "includeFiles must be a boolean".to_string(),
                Some("VALIDATION"),
            ));
        }
    };
    let normalized_query = normalize_local_search_query(&query);
    if normalized_query.is_empty() {
        return Ok(json!({ "entries": [], "truncated": false }));
    }
    let include_dotfiles = normalized_query.starts_with('.');
    let deadline = Instant::now() + LOCAL_SEARCH_TIME_BUDGET;
    let mut ranked: Vec<RankedLocalSearchEntry> = Vec::new();
    let mut truncated = false;
    let mut current_level: Vec<(PathBuf, usize)> = vec![(root, 0)];
    while !current_level.is_empty() {
        if Instant::now() > deadline {
            truncated = true;
            break;
        }
        let results = scan_local_directories_with_bounded_concurrency(
            current_level,
            &normalized_query,
            include_files,
            include_dotfiles,
            limit,
            deadline,
        );
        let mut next_level: Vec<(PathBuf, usize)> = Vec::new();
        for result in results {
            for candidate in result.ranked {
                insert_ranked_local_entry(&mut ranked, candidate, limit);
            }
            next_level.extend(result.next_directories);
        }
        current_level = next_level;
    }
    let entries: Vec<Value> = ranked
        .into_iter()
        .map(|candidate| {
            json!({
                "path": candidate.path,
                "name": candidate.name,
                "kind": candidate.kind,
                "parentPath": candidate.parent_path,
            })
        })
        .collect();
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

    fn result_entries(result: &Value) -> &Vec<Value> {
        result["entries"].as_array().expect("entries array")
    }

    fn result_field(result: &Value, key: &str) -> Vec<String> {
        result_entries(result)
            .iter()
            .map(|entry| entry[key].as_str().expect("string field").to_string())
            .collect()
    }

    #[test]
    fn normalizes_workspace_entry_search_queries() {
        assert_eq!(
            normalize_workspace_entry_search_query("  Composer "),
            "composer"
        );
        assert_eq!(normalize_workspace_entry_search_query("./comp"), "comp");
        assert_eq!(normalize_workspace_entry_search_query("@Composer"), "composer");
        assert_eq!(
            normalize_workspace_entry_search_query("/apps/web"),
            "apps/web"
        );
        assert_eq!(normalize_workspace_entry_search_query(".././x"), "x");
        assert_eq!(
            normalize_workspace_entry_search_query("apps/web.ts"),
            "apps/web.ts"
        );
        assert_eq!(normalize_workspace_entry_search_query("./"), "");
        assert_eq!(normalize_workspace_entry_search_query("   "), "");
    }

    #[test]
    fn normalizes_local_search_queries_without_eating_dotfiles() {
        assert_eq!(normalize_local_search_query("  Projects "), "projects");
        assert_eq!(normalize_local_search_query("@.env"), ".env");
        assert_eq!(normalize_local_search_query("./proj"), "proj");
        assert_eq!(normalize_local_search_query("/apps/web"), "apps/web");
        assert_eq!(normalize_local_search_query(".././x"), ".././x");
        assert_eq!(normalize_local_search_query("@./"), "");
    }

    #[test]
    fn scores_workspace_entry_categories_and_fuzzy_subsequences() {
        assert_eq!(score_entry("central-icons.tsx", "file", "", ""), Some(1));
        assert_eq!(score_entry("src", "directory", "", ""), Some(0));
        assert_eq!(
            score_entry(
                "central-icons.tsx",
                "file",
                "central-icons.tsx",
                "/central-icons.tsx"
            ),
            Some(0)
        );
        assert_eq!(
            score_entry("src/config.ts", "file", "src/config.ts", "/src/config.ts"),
            Some(1)
        );
        assert_eq!(
            score_entry("src/composer.tsx", "file", "comp", "/comp"),
            Some(2)
        );
        assert_eq!(
            score_entry("src/xcomposer.tsx", "file", "comp", "/comp"),
            Some(3)
        );
        let name_fuzzy = score_entry("src/c-o-m-p.ts", "file", "comp", "/comp")
            .expect("name fuzzy match");
        assert!((100..1000).contains(&name_fuzzy));

        assert_eq!(
            score_entry("src/components/foo.ts", "file", "src/comp", "/src/comp"),
            Some(1000)
        );
        assert_eq!(
            score_entry(
                "apps/web/public/central-icons-fill/3d.svg",
                "file",
                "cent",
                "/cent"
            ),
            Some(1001)
        );
        assert_eq!(
            score_entry("src/foo.ts", "file", "c/foo", "/c/foo"),
            Some(1002)
        );
        let path_fuzzy = score_entry("src/foo.ts", "file", "sft", "/sft")
            .expect("path fuzzy match");
        assert!((1100..1200).contains(&path_fuzzy));
        assert_eq!(
            score_entry("src/foo.ts", "file", "zzz", "/zzz"),
            None
        );
    }

    #[test]
    fn subsequence_scoring_matches_upstream_penalties() {
        assert_eq!(score_subsequence_match("central-icons.tsx", "cent"), Some(13));
        assert_eq!(score_subsequence_match("abc", "ac"), Some(5));
        assert_eq!(score_subsequence_match("abc", "ca"), None);
        assert_eq!(score_subsequence_match("anything", ""), Some(0));
    }

    #[test]
    fn search_entries_ranks_name_matches_above_ancestor_matches() {
        let dir = temp_dir("name-first");
        write_file(&dir, "apps/web/src/lib/central-icons.tsx");
        write_file(&dir, "apps/web/public/central-icons-fill/3d.svg");
        write_file(&dir, "apps/web/public/central-icons-fill/4k.svg");
        write_file(&dir, "apps/web/public/central-icons-reversed/at.svg");

        let result = search_entries(&json!({
            "cwd": dir,
            "query": "cent",
            "kind": "file",
            "limit": 10
        }))
        .expect("search result");
        let paths = result_field(&result, "path");

        assert_eq!(paths[0], "apps/web/src/lib/central-icons.tsx");
        assert!(paths.contains(&"apps/web/public/central-icons-fill/3d.svg".to_string()));
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_entries_breaks_score_ties_towards_shallower_entries() {
        let dir = temp_dir("depth-tiebreak");
        write_file(&dir, "zz/deep/nested/config.ts");
        write_file(&dir, "config.ts");

        let result = search_entries(&json!({
            "cwd": dir,
            "query": "config.ts",
            "limit": 10
        }))
        .expect("search result");
        let paths = result_field(&result, "path");

        assert_eq!(paths[0], "config.ts");
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_entries_orders_equal_scores_and_depth_by_localeish_path() {
        let dir = temp_dir("equal-path-order");
        write_file(&dir, "Beta.ts");
        write_file(&dir, "alpha.ts");

        let result = search_entries(&json!({
            "cwd": dir,
            "query": "ts",
            "limit": 10
        }))
        .expect("search result");
        let paths = result_field(&result, "path");

        assert_eq!(paths, vec!["alpha.ts", "Beta.ts"]);
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_entries_normalizes_prefixes_and_empty_normalized_query() {
        let dir = temp_dir("normalized-search");
        write_file(&dir, "src/components/Composer.tsx");
        write_file(&dir, "README.md");

        let prefixed = search_entries(&json!({
            "cwd": dir,
            "query": "@./Composer",
            "limit": 10
        }))
        .expect("prefixed search");
        let prefixed_paths = result_field(&prefixed, "path");
        assert!(prefixed_paths.contains(&"src/components/Composer.tsx".to_string()));

        let empty = search_entries(&json!({
            "cwd": dir,
            "query": "./",
            "limit": 10
        }))
        .expect("empty normalized search");
        let kinds = result_field(&empty, "kind");
        assert!(kinds.contains(&"directory".to_string()));
        assert!(kinds.contains(&"file".to_string()));
        let first_file = kinds.iter().position(|kind| kind == "file").expect("file kind");
        assert!(kinds[..first_file].iter().all(|kind| kind == "directory"));
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_entries_filters_kind_before_ranking_and_truncation() {
        let dir = temp_dir("kind-before-ranking");
        write_file(&dir, "composer.tsx");
        std::fs::create_dir_all(dir.join("compo-dir1")).expect("create dir");
        std::fs::create_dir_all(dir.join("compo-dir2")).expect("create dir");

        let result = search_entries(&json!({
            "cwd": dir,
            "query": "compo",
            "kind": "file",
            "limit": 1
        }))
        .expect("search result");
        let paths = result_field(&result, "path");

        assert_eq!(paths, vec!["composer.tsx"]);
        assert_eq!(result["truncated"], json!(false));
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_entries_reports_truncated_when_matches_exceed_limit() {
        let dir = temp_dir("search-limit");
        write_file(&dir, "src/components/Composer.tsx");
        write_file(&dir, "src/components/composePrompt.ts");
        write_file(&dir, "docs/composition.md");

        let result = search_entries(&json!({
            "cwd": dir,
            "query": "cmp",
            "limit": 1
        }))
        .expect("search result");

        assert_eq!(result_entries(&result).len(), 1);
        assert_eq!(result["truncated"], json!(true));
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_local_entries_surfaces_dotfiles_when_query_keeps_leading_dot() {
        let root = temp_dir("local-dotfiles");
        write_file(&root, ".env");
        write_file(&root, "envelope.txt");

        let dot = search_local_entries(&json!({ "rootPath": root, "query": ".env" }))
            .expect("dot search");
        assert!(result_field(&dot, "name").contains(&".env".to_string()));

        let plain = search_local_entries(&json!({ "rootPath": root, "query": "env" }))
            .expect("plain search");
        let names = result_field(&plain, "name");
        assert!(!names.contains(&".env".to_string()));
        assert!(names.contains(&"envelope.txt".to_string()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn search_local_entries_strips_mention_and_path_noise() {
        let root = temp_dir("local-prefix");
        write_file(&root, ".env");
        write_file(&root, "projects/demo.txt");

        let mention = search_local_entries(&json!({ "rootPath": root, "query": "@.env" }))
            .expect("mention search");
        assert!(result_field(&mention, "name").contains(&".env".to_string()));

        let path = search_local_entries(&json!({ "rootPath": root, "query": "./proj" }))
            .expect("path search");
        assert!(result_field(&path, "name").contains(&"projects".to_string()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn search_local_entries_walks_with_ranking_ignored_dirs_and_include_files() {
        let root = temp_dir("local-walk");
        write_file(&root, "project.ts");
        write_file(&root, "myproject.ts");
        write_file(&root, "beta/alpha.ts");
        write_file(&root, "node_modules/pkg/alpha.js");
        write_file(&root, "dist/alpha.js");
        write_file(&root, ".hidden-alpha");

        let result = search_local_entries(&json!({ "rootPath": root, "query": "project.ts" }))
            .expect("ranked local search");
        let names = result_field(&result, "name");
        assert_eq!(names.first().map(String::as_str), Some("project.ts"));
        assert!(names.contains(&"myproject.ts".to_string()));

        let alpha = search_local_entries(&json!({ "rootPath": root, "query": "alpha" }))
            .expect("filtered local search");
        let alpha_paths = result_field(&alpha, "path");
        assert!(alpha_paths.iter().all(|path| !path.contains("node_modules")));
        assert!(alpha_paths.iter().all(|path| !path.contains("dist")));
        assert!(alpha_paths.iter().all(|path| !path.contains(".hidden-alpha")));

        let dirs_only = search_local_entries(&json!({
            "rootPath": root,
            "query": "beta",
            "includeFiles": false
        }))
        .expect("directories-only search");
        let entries = result_entries(&dirs_only);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], json!("beta"));
        assert_eq!(entries[0]["kind"], json!("directory"));
        assert_eq!(
            entries[0]["path"],
            json!(root.join("beta").to_string_lossy().to_string())
        );
        assert_eq!(
            entries[0]["parentPath"],
            json!(root.to_string_lossy().to_string())
        );

        let empty = search_local_entries(&json!({ "rootPath": root, "query": "@" }))
            .expect("empty normalized search");
        assert_eq!(empty, json!({ "entries": [], "truncated": false }));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn search_local_entries_stops_recursing_below_max_depth() {
        let root = temp_dir("local-depth");
        write_file(&root, "d1/d2/d3/d4/d5/target.txt");
        write_file(&root, "d1/d2/d3/d4/d5/d6/target.txt");

        let result = search_local_entries(&json!({ "rootPath": root, "query": "target.txt" }))
            .expect("depth search");
        let paths = result_field(&result, "path");

        let in_depth = root
            .join("d1")
            .join("d2")
            .join("d3")
            .join("d4")
            .join("d5")
            .join("target.txt");
        let too_deep = in_depth.with_file_name("d6").join("target.txt");
        assert!(paths.contains(&in_depth.to_string_lossy().to_string()));
        assert!(!paths.contains(&too_deep.to_string_lossy().to_string()));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn search_entries_trims_whitespace_and_measures_query_in_code_units() {
        let dir = temp_dir("trimmed-cwd-query");
        write_file(&dir, "src/Composer.tsx");

        let max_length_multibyte = "é".repeat(QUERY_MAX);
        let accepted = search_entries(&json!({
            "cwd": format!("  {}  ", dir.display()),
            "query": format!("  {max_length_multibyte}  "),
            "limit": 10
        }))
        .expect("trimmed cwd and code-unit-length query accepted");
        assert!(result_entries(&accepted).is_empty());

        let error = search_entries(&json!({
            "cwd": dir,
            "query": "é".repeat(QUERY_MAX + 1),
            "limit": 10
        }))
        .expect_err("query longer than max code units rejected");
        assert_eq!(error.1.as_deref(), Some("VALIDATION"));

        let matched = search_entries(&json!({
            "cwd": format!(" {} ", dir.display()),
            "query": "  Composer  ",
            "limit": 10
        }))
        .expect("trimmed cwd search");
        assert!(result_field(&matched, "path").contains(&"src/Composer.tsx".to_string()));
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_entries_reports_root_scan_failure_with_scan_error_shape() {
        let missing_dir = temp_dir("search-missing-root");
        std::fs::remove_dir_all(&missing_dir).expect("remove temp dir");
        let error = search_entries(&json!({
            "cwd": missing_dir,
            "query": "src",
            "limit": 10
        }))
        .expect_err("expected missing root scan failure");
        assert!(
            error.0.starts_with(&format!(
                "Unable to scan workspace entries at '{}':",
                missing_dir.display()
            )),
            "unexpected error: {}",
            error.0
        );
        assert_eq!(error.1, None);
        clear_workspace_index_cache(&missing_dir);

        let parent = temp_dir("search-file-root");
        let root_file = parent.join("workspace.txt");
        std::fs::write(&root_file, "not a directory").expect("write file root");
        let error = search_entries(&json!({
            "cwd": root_file,
            "query": "src",
            "limit": 10
        }))
        .expect_err("expected non-directory root scan failure");
        assert!(
            error.0.starts_with(&format!(
                "Unable to scan workspace entries at '{}':",
                root_file.display()
            )),
            "unexpected error: {}",
            error.0
        );
        assert_eq!(error.1, None);
        clear_workspace_index_cache(&root_file);
        std::fs::remove_dir_all(&parent).ok();
    }

    #[test]
    fn search_entries_rejects_non_literal_kind() {
        let dir = temp_dir("kind-validate");
        write_file(&dir, "a.ts");

        for kind in [json!(null), json!("symlink"), json!(7)] {
            let error = search_entries(&json!({
                "cwd": dir,
                "query": "a",
                "kind": kind,
                "limit": 10
            }))
            .expect_err("invalid kind rejected");
            assert_eq!(error.1.as_deref(), Some("VALIDATION"));
        }
        clear_workspace_index_cache(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn search_local_entries_trims_root_path_and_validates_inputs() {
        let root = temp_dir("local-trim-validate");
        write_file(&root, "project.ts");

        let trimmed = search_local_entries(&json!({
            "rootPath": format!("  {}  ", root.display()),
            "query": "project"
        }))
        .expect("trimmed root search");
        assert!(result_field(&trimmed, "name").contains(&"project.ts".to_string()));

        for limit in [json!(0), json!(101), json!(-1), json!("10")] {
            let error = search_local_entries(&json!({
                "rootPath": root,
                "query": "project",
                "limit": limit
            }))
            .expect_err("invalid limit rejected");
            assert_eq!(error.1.as_deref(), Some("VALIDATION"));
        }

        let error = search_local_entries(&json!({
            "rootPath": root,
            "query": "project",
            "includeFiles": "yes"
        }))
        .expect_err("non-boolean includeFiles rejected");
        assert_eq!(error.1.as_deref(), Some("VALIDATION"));

        let clamped = search_local_entries(&json!({
            "rootPath": root,
            "query": "project",
            "limit": 75
        }))
        .expect("valid limit above default clamps");
        assert!(result_field(&clamped, "name").contains(&"project.ts".to_string()));

        std::fs::remove_dir_all(&root).ok();
    }
}
