//! `server.listLocalServers` / `server.stopLocalServer` — enumerate TCP
//! listeners on this machine so the UI can attribute and stop stray dev
//! servers. Backed by `lsof`/`ps` (no procfs assumptions).

use regex::Regex;
use reqwest::Url;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::process_argument_redaction::redact_process_table_args;
use crate::todo::WsErr;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("LOCAL_SERVERS"))
}

#[derive(Clone)]
struct Proc {
    command: String,
    addresses: Vec<(String, u32, &'static str)>,
}

fn strip_lsof_listen_suffix(name: &str) -> &str {
    const SUFFIX: &[u8] = b"(LISTEN)";
    let trimmed = name.trim_end();
    if trimmed.len() >= SUFFIX.len()
        && trimmed.as_bytes()[trimmed.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX)
    {
        let before = &trimmed[..trimmed.len() - SUFFIX.len()];
        let before_trimmed = before.trim_end();
        if before_trimmed.len() < before.len() {
            return before_trimmed.trim();
        }
    }
    trimmed.trim()
}

fn parse_lsof_port(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let port = raw.parse::<u32>().ok()?;
    (1..=65535).contains(&port).then_some(port)
}

fn parse_lsof_endpoint(name: &str, protocol: &str) -> Option<(String, u32, &'static str)> {
    let cleaned = strip_lsof_listen_suffix(name);
    if let Some(rest) = cleaned.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            if close > 0 {
                let host = &rest[..close];
                if let Some(port_part) = rest[close + 1..].strip_prefix(':') {
                    if !port_part.is_empty()
                        && port_part.bytes().all(|byte| byte.is_ascii_digit())
                    {
                        let port = port_part.parse::<u32>().ok()?;
                        return if (1..=65535).contains(&port) {
                            Some((host.to_string(), port, "tcp6"))
                        } else {
                            None
                        };
                    }
                }
            }
        }
    }

    let separator_index = cleaned.rfind(':')?;
    let raw_host = cleaned[..separator_index].trim();
    let raw_port = cleaned[separator_index + 1..].trim();
    let port = parse_lsof_port(raw_port)?;
    let host = if raw_host.is_empty() { "*" } else { raw_host };
    let family = if host.contains(':') {
        "tcp6"
    } else if protocol == "tcp" && host == "*" {
        "tcp"
    } else {
        "tcp4"
    };
    Some((host.to_string(), port, family))
}

fn parse_lsof_tcp_listen_output(output: &str) -> BTreeMap<u32, Proc> {
    let mut map: BTreeMap<u32, Proc> = BTreeMap::new();
    let mut current_pid: Option<u32> = None;
    let mut current_command = String::new();
    let mut current_protocol = "tcp";
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.len() < 2 {
            continue;
        }
        let mut chars = line.chars();
        let Some(field) = chars.next() else {
            continue;
        };
        let value = chars.as_str();
        match field {
            'p' => {
                current_pid = value
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|pid| *pid > 0);
                current_command.clear();
                current_protocol = "tcp";
            }
            'c' => current_command = value.trim().to_string(),
            'P' => current_protocol = "tcp",
            'n' => {
                let Some(pid) = current_pid else {
                    continue;
                };
                let endpoint = parse_lsof_endpoint(value, current_protocol);
                let Some((host, port, family)) = endpoint else {
                    continue;
                };
                let command = if current_command.is_empty() {
                    "unknown".to_string()
                } else {
                    current_command.clone()
                };
                map.entry(pid)
                    .or_insert_with(|| Proc {
                        command,
                        addresses: Vec::new(),
                    })
                    .addresses
                    .push((host, port, family));
            }
            _ => {}
        }
    }
    map
}

fn listeners() -> BTreeMap<u32, Proc> {
    if cfg!(windows) {
        return BTreeMap::new();
    }
    let Ok(out) = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcPn"])
        .output()
    else {
        return BTreeMap::new();
    };
    parse_lsof_tcp_listen_output(&String::from_utf8_lossy(&out.stdout))
}

static PS_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*([0-9]+)[ \t]+([0-9]+)[ \t]+(.+?)[ \t]*$").expect("ps row pattern")
});

/// Parses `ps -ww -o pid= -o ppid= -o command=` rows into pid -> (ppid, raw
/// command line). Mirrors upstream `parseProcessInfo`, keeping the raw text for
/// internal lineage classification.
fn parse_process_info(output: &str) -> HashMap<u32, (Option<u32>, String)> {
    let mut rows = HashMap::new();
    for line in output.lines() {
        let Some(captures) = PS_ROW_RE.captures(line) else {
            continue;
        };
        let Some(pid) = captures
            .get(1)
            .and_then(|matched| matched.as_str().parse::<u32>().ok())
        else {
            continue;
        };
        let Some(ppid) = captures
            .get(2)
            .and_then(|matched| matched.as_str().parse::<u32>().ok())
        else {
            continue;
        };
        let command_line = captures.get(3).map(|matched| matched.as_str()).unwrap_or("");
        rows.insert(pid, (Some(ppid), command_line.to_string()));
    }
    rows
}

/// Parses `lsof -d cwd -Fn` records into pid -> working directory. Keeps the
/// first non-empty cwd line per pid and ignores malformed records.
fn parse_lsof_cwd_output(output: &str) -> HashMap<u32, String> {
    let mut cwd_by_pid = HashMap::new();
    let mut current_pid: Option<u32> = None;
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.len() < 2 {
            continue;
        }
        let Some(field) = line.chars().next() else {
            continue;
        };
        let value = &line[field.len_utf8()..];
        match field {
            'p' => {
                current_pid = value
                    .parse::<u32>()
                    .ok()
                    .filter(|pid| *pid > 0);
            }
            'n' => {
                if let Some(pid) = current_pid {
                    let cwd = value.trim();
                    if !cwd.is_empty() && !cwd_by_pid.contains_key(&pid) {
                        cwd_by_pid.insert(pid, cwd.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    cwd_by_pid
}

fn read_process_info_batch(pids: &[u32]) -> HashMap<u32, (Option<u32>, String)> {
    if pids.is_empty() || cfg!(windows) {
        return HashMap::new();
    }
    let pid_list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(out) = Command::new("ps")
        .args([
            "-ww",
            "-o",
            "pid=",
            "-o",
            "ppid=",
            "-o",
            "command=",
            "-p",
            pid_list.as_str(),
        ])
        .output()
    else {
        return HashMap::new();
    };
    parse_process_info(&String::from_utf8_lossy(&out.stdout))
}

fn read_process_cwd_batch(pids: &[u32]) -> HashMap<u32, String> {
    if pids.is_empty() || cfg!(windows) {
        return HashMap::new();
    }
    let pid_list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(out) = Command::new("lsof")
        .args(["-a", "-d", "cwd", "-Fn", "-p", pid_list.as_str()])
        .output()
    else {
        return HashMap::new();
    };
    parse_lsof_cwd_output(&String::from_utf8_lossy(&out.stdout))
}

/// Walks up to `PROCESS_LINEAGE_MAX_DEPTH` batched `ps` probes, one batch per
/// ancestry level, so listener pids plus ancestors are read together.
fn read_process_info_with_ancestors_with<F>(
    pids: &[u32],
    mut read_batch: F,
) -> HashMap<u32, (Option<u32>, String)>
where
    F: FnMut(&[u32]) -> HashMap<u32, (Option<u32>, String)>,
{
    let mut all_process_info: HashMap<u32, (Option<u32>, String)> = HashMap::new();
    let mut pending_pids: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| *pid > 1)
        .collect();
    pending_pids.sort_unstable();
    pending_pids.dedup();

    for _ in 0..PROCESS_LINEAGE_MAX_DEPTH {
        if pending_pids.is_empty() {
            break;
        }
        let batch = read_batch(&pending_pids);
        let mut parent_pids = Vec::new();
        for (pid, (ppid, command_line)) in batch {
            all_process_info.insert(pid, (ppid, command_line));
            if let Some(ppid) = ppid {
                parent_pids.push(ppid);
            }
        }
        let mut next_pids: Vec<u32> = parent_pids
            .into_iter()
            .filter(|ppid| *ppid > 1 && !all_process_info.contains_key(ppid))
            .collect();
        next_pids.sort_unstable();
        next_pids.dedup();
        pending_pids = next_pids;
    }
    all_process_info
}

fn read_process_info_with_ancestors(pids: &[u32]) -> HashMap<u32, (Option<u32>, String)> {
    read_process_info_with_ancestors_with(pids, read_process_info_batch)
}

/// Batches one `lsof -d cwd` probe for listener pids plus every ancestor pid
/// discovered by the lineage walk, matching upstream
/// `readProcessCwdBatch([...pids, ...processInfoByPid.keys()])`.
fn read_process_cwd_with_lineage_with<F>(
    pids: &[u32],
    process_info: &HashMap<u32, (Option<u32>, String)>,
    mut read_batch: F,
) -> HashMap<u32, String>
where
    F: FnMut(&[u32]) -> HashMap<u32, String>,
{
    let mut cwd_pids: Vec<u32> = pids
        .iter()
        .copied()
        .chain(process_info.keys().copied())
        .collect();
    cwd_pids.sort_unstable();
    cwd_pids.dedup();
    read_batch(&cwd_pids)
}

/// `kill(pid, 0)`: whether the process exists and this user may signal it.
fn kill_zero(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn is_process_signalable(pid: u32) -> bool {
    if pid == std::process::id() || cfg!(windows) {
        return false;
    }
    kill_zero(pid)
}

fn is_process_alive(pid: u32) -> bool {
    kill_zero(pid)
}

pub(crate) fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    crate::projects_fileops::iso8601(secs)
}

fn address_url(host: &str, port: u32) -> Option<String> {
    if port == 0 || port > 65535 {
        return None;
    }
    let host = host.trim().trim_matches(['[', ']']);
    match host {
        "*" | "0.0.0.0" | "::" => Some(format!("http://localhost:{port}")),
        _ if host.contains(':') => Some(format!("http://[{host}]:{port}")),
        _ => Some(format!("http://{host}:{port}")),
    }
}

/// Approximates JavaScript's default `localeCompare` ordering (ICU root/en-US
/// ASCII order) for lsof host strings: punctuation before digits before
/// letters, case-insensitive first with lowercase before uppercase on ties.
fn localeish_host_compare(left: &str, right: &str) -> std::cmp::Ordering {
    const PRIMARY_ORDER: &str =
        "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";
    fn primary_rank(ch: char) -> usize {
        let folded = if ch.is_ascii_uppercase() {
            ch.to_ascii_lowercase()
        } else {
            ch
        };
        PRIMARY_ORDER
            .find(folded)
            .unwrap_or(PRIMARY_ORDER.len() + ch as usize)
    }
    for (left_char, right_char) in left.chars().zip(right.chars()) {
        let left_rank = primary_rank(left_char);
        let right_rank = primary_rank(right_char);
        if left_rank != right_rank {
            return left_rank.cmp(&right_rank);
        }
    }
    let left_len = left.chars().count();
    let right_len = right.chars().count();
    if left_len != right_len {
        return left_len.cmp(&right_len);
    }
    for (left_char, right_char) in left.chars().zip(right.chars()) {
        let left_upper = left_char.is_ascii_uppercase();
        let right_upper = right_char.is_ascii_uppercase();
        if left_upper != right_upper {
            return if left_upper {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            };
        }
    }
    std::cmp::Ordering::Equal
}

const PROCESS_LINEAGE_MAX_DEPTH: usize = 4;

/// Chromium/Electron child processes can hold a localhost port while being app
/// internals rather than dev servers; `--type=` is their precise child marker.
static CHROMIUM_CHILD_ARGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)--type=(?:renderer|gpu-process|gpu|utility|zygote|plugin|ppapi|broker|crashpad-handler)\b",
    )
    .expect("chromium child pattern")
});

/// Electron/Chromium per-role helper executables ("Slack Helper (GPU)") are
/// filtered by name so they are excluded even without a readable arg list.
static APP_HELPER_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bhelper\s*\((?:renderer|gpu|plugin|alerts)\)").expect("helper pattern")
});

static NEXT_DEV: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bnext\s+dev\b").expect("next dev pattern"));

/// Ordered text fallbacks for dev-tool identities after command-name matching.
static TEXT_KIND_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"(?i)(^|[\s/\\])vite(?:\.js|\.mjs|\.cjs)?(?:\s|$)", "Vite"),
        (r"(?i)\bnext\s+dev\b", "Next.js"),
        (r"(?i)\bnuxt\b", "Nuxt"),
        (r"(?i)\bastro\b", "Astro"),
        (r"(?i)\bwebpack(?:-dev-server|\s+serve)\b", "Webpack"),
        (r"(?i)\bparcel\b", "Parcel"),
        (r"(?i)\buvicorn\b", "Uvicorn"),
        (r"(?i)\bflask\b", "Flask"),
        (r"(?i)(?:manage\.py\s+runserver)|\bdjango\b", "Django"),
        (r"(?i)(?:php\s+artisan\s+serve)|\blaravel\b", "Laravel"),
        (r"(?i)\brails\s+(?:s|server)\b", "Rails"),
        (r"(?i)\bgo\s+run\b", "Go"),
        (r"(?i)\bcargo\s+run\b", "Cargo"),
        (r"(?i)\bdotnet\s+(?:watch|run)\b", "Dotnet"),
        (r"(?i)\bdeno\s+(?:task\s+)?(?:dev|serve|run)\b", "Deno"),
        (r"(?i)\bpython3?\s+-m\s+http\.server\b", "Python"),
        (r"(?i)\bphp\s+-S\s+", "PHP"),
        (r"(?i)\breact-scripts\s+start\b", "React"),
    ]
    .into_iter()
    .map(|(pattern, label)| (Regex::new(pattern).expect("dev kind pattern"), label))
    .collect()
});

/// Broad dev-tool signal for runs that are not a named tool (e.g. wrappers).
static DEV_ARGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(astro|expo|flask|next\s+dev|nodemon|nuxt|parcel|react-scripts\s+start|remix|rsbuild|rspack|svelte-kit|turbo|vite|webpack-dev-server)\b|(?:manage\.py\s+runserver)|(?:php\s+(?:artisan\s+serve|-S\s+))|(?:rails\s+(?:s|server))|(?:uvicorn\b)|(?:webpack\s+serve)|(?:go\s+run\b)|(?:cargo\s+run\b)|(?:dotnet\s+(?:watch|run)\b)|(?:deno\s+(?:task\s+)?(?:dev|serve|run)\b)|(?:python3?\s+-m\s+http\.server\b)|(?:dev-runner\.[cm]?ts\s+dev[:_-][A-Za-z0-9:_-]+)",
    )
    .expect("dev args pattern")
});

static DEV_SCRIPT_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:dev|dev[:_-].+|.+[:_-]dev|electron:dev|dev:electron|dev:desktop|desktop:dev|start:desktop)$",
    )
    .expect("dev script name pattern")
});

static DEV_SCRIPT_FROM_ARGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:bun|npm|pnpm|yarn)\s+(?:run\s+)?([A-Za-z0-9:_-]+)\b")
        .expect("dev script args pattern")
});

const EXCLUDED_PROCESS_PATTERNS: &[&str] = &[
    "airplayxpchelper",
    "controlcenter",
    "cursor helper",
    "figma",
    "google chrome",
    "linear helper",
    "logioptionsplus",
    "rapportd",
    "raycast",
    "safari",
    "spotify",
];

/// Process-lineage-aware lookups for `ps`/`lsof` results. Loaded in batches per
/// poll: listener pids plus ancestors for `ps`, and those pids for `lsof -d cwd`.
#[derive(Default)]
struct ProcTable {
    info: HashMap<u32, (Option<u32>, String)>,
    cwds: HashMap<u32, String>,
}

impl ProcTable {
    fn load(pids: &[u32]) -> Self {
        let info = read_process_info_with_ancestors(pids);
        let cwds = read_process_cwd_with_lineage_with(pids, &info, read_process_cwd_batch);
        Self { info, cwds }
    }

    fn info(&self, pid: u32) -> (Option<u32>, String) {
        self.info
            .get(&pid)
            .cloned()
            .unwrap_or((None, String::new()))
    }

    fn cwd(&self, pid: u32) -> Option<String> {
        self.cwds.get(&pid).cloned()
    }

    /// Command lines from the listener up its ancestry, so a generic port-holder
    /// can still be classified by the dev tool that spawned it.
    fn lineage_command_lines(&self, pid: u32) -> Option<String> {
        let mut lines = Vec::new();
        let mut seen = HashSet::new();
        let mut current = pid;
        for _ in 0..PROCESS_LINEAGE_MAX_DEPTH {
            if !seen.insert(current) {
                break;
            }
            let (ppid, args) = self.info(current);
            if !args.trim().is_empty() {
                lines.push(args);
            }
            match ppid {
                Some(parent) if parent > 1 => current = parent,
                _ => break,
            }
        }
        (!lines.is_empty()).then(|| lines.join(" "))
    }

    /// Working directory resolved from the listener or its nearest ancestor, so a
    /// generic child inherits the dev tool's directory for attribution.
    fn cwd_with_lineage(&self, pid: u32) -> Option<String> {
        let mut seen = HashSet::new();
        let mut current = pid;
        for _ in 0..PROCESS_LINEAGE_MAX_DEPTH {
            if !seen.insert(current) {
                break;
            }
            if let Some(cwd) = self.cwd(current) {
                return Some(cwd);
            }
            let (ppid, _) = self.info(current);
            match ppid {
                Some(parent) if parent > 1 => current = parent,
                _ => break,
            }
        }
        None
    }
}

/// Split a command line into tokens, honoring single and double quotes.
fn tokenize_command_line(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_token = false;
    for ch in line.chars() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                    has_token = true;
                } else if ch.is_whitespace() {
                    if has_token {
                        tokens.push(std::mem::take(&mut current));
                        has_token = false;
                    }
                } else {
                    current.push(ch);
                    has_token = true;
                }
            }
        }
    }
    if has_token {
        tokens.push(current);
    }
    tokens.retain(|token| !token.is_empty());
    tokens
}

/// Lowercased executable basename with a JS wrapper extension removed.
fn command_token_name(token: &str) -> String {
    let trimmed = token.trim_matches(['"', '\'']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lowered = base.to_ascii_lowercase();
    for extension in [".mjs", ".cjs", ".js"] {
        if let Some(stripped) = lowered.strip_suffix(extension) {
            return stripped.to_string();
        }
    }
    lowered
}

/// The tool identity: the first command-line token when present, else the
/// process command from `lsof`.
fn normalize_command_name(command: &str, args: &str) -> String {
    tokenize_command_line(args)
        .first()
        .map(|token| command_token_name(token))
        .unwrap_or_else(|| command_token_name(command))
}

fn process_command_tokens(command: &str, args: &str) -> Vec<String> {
    tokenize_command_line(&format!("{command} {args}"))
}

fn is_expo_dev_server_command(command: &str, args: &str) -> bool {
    process_command_tokens(command, args).iter().any(|token| {
        let normalized = token.replace('\\', "/").to_ascii_lowercase();
        command_token_name(token) == "expo" || normalized.contains("/node_modules/@expo/cli/")
    })
}

fn is_metro_dev_server_command(command: &str, args: &str) -> bool {
    let tokens = process_command_tokens(command, args);
    let token_names: Vec<String> = tokens
        .iter()
        .map(|token| command_token_name(token))
        .collect();
    let react_native_index = token_names.iter().position(|name| name == "react-native");
    token_names.iter().any(|name| name == "metro")
        || tokens.iter().any(|token| {
            token
                .replace('\\', "/")
                .to_ascii_lowercase()
                .contains("/node_modules/metro/")
        })
        || react_native_index
            .is_some_and(|index| token_names[index + 1..].iter().any(|name| name == "start"))
}

fn direct_dev_label(command_name: &str) -> Option<&'static str> {
    match command_name {
        "air" => Some("Air"),
        "artisan" => Some("Laravel"),
        "astro" => Some("Astro"),
        "bunx" => Some("Bun"),
        "expo" => Some("Expo"),
        "flask" => Some("Flask"),
        "next" => Some("Next.js"),
        "nuxt" => Some("Nuxt"),
        "parcel" => Some("Parcel"),
        "rails" => Some("Rails"),
        "serve" => Some("Serve"),
        "vite" => Some("Vite"),
        "webpack-dev-server" => Some("Webpack"),
        _ => None,
    }
}

/// Listeners that must never be reported as dev servers: privileged ports,
/// databases/system daemons, Chromium/Electron children, and the app's own
/// processes. Mirrors upstream `isIgnoredLocalServerProcess`.
fn is_ignored_local_server_process(command: &str, args: &str, ports: &[u32]) -> bool {
    let text = format!("{command} {args}").to_ascii_lowercase();
    let command_name = normalize_command_name(command, args);
    if ports.iter().all(|port| *port < 1024) {
        return true;
    }
    if matches!(
        command_name.as_str(),
        "memcached" | "mongod" | "mysql" | "mysqld" | "postgres" | "postgresql" | "redis-server"
    ) {
        return true;
    }
    if CHROMIUM_CHILD_ARGS.is_match(args) || APP_HELPER_COMMAND.is_match(command) {
        return true;
    }
    if matches!(
        command_name.as_str(),
        "electron" | "electron helper" | "electron helper (renderer)" | "synara" | "synara-shell"
    ) {
        return true;
    }
    EXCLUDED_PROCESS_PATTERNS
        .iter()
        .any(|pattern| text.contains(pattern))
}

fn is_dev_script_name(script_name: &str) -> bool {
    DEV_SCRIPT_NAME.is_match(script_name)
}

fn dev_script_name_from_args(args: &str) -> Option<String> {
    DEV_SCRIPT_FROM_ARGS
        .captures(args)
        .and_then(|captures| captures.get(1))
        .map(|script| script.as_str().to_string())
}

/// Classify a listener as a dev server and return its human-facing tool label,
/// or `None` when it is not a dev server. Mirrors upstream
/// `detectDevServerKindFromText`.
fn detect_dev_server_kind_from_text(command: &str, args: &str) -> Option<&'static str> {
    let command_name = normalize_command_name(command, args);
    let text = format!("{command} {args}").to_ascii_lowercase();
    if is_expo_dev_server_command(command, args) {
        return Some("Expo");
    }
    if is_metro_dev_server_command(command, args) {
        return Some("Metro");
    }
    if let Some(label) = direct_dev_label(&command_name) {
        if command_name == "next" && !NEXT_DEV.is_match(args) {
            return None;
        }
        return Some(label);
    }
    if let Some(label) = TEXT_KIND_PATTERNS
        .iter()
        .find_map(|(pattern, label)| pattern.is_match(&text).then_some(*label))
    {
        return Some(label);
    }
    if let Some(script_name) = dev_script_name_from_args(args) {
        if is_dev_script_name(&script_name) {
            return Some("Dev Server");
        }
    }
    if DEV_ARGS.is_match(&text) {
        return Some("Dev Server");
    }
    None
}

/// Public diagnostic argument text: redact secrets fail-closed, then cap at
/// upstream `MAX_PROCESS_ARGS_CHARS`. Raw text stays available internally for
/// lineage classification.
fn public_local_server_args(raw_args: &str) -> String {
    redact_process_table_args(raw_args)
}

const PAGE_TITLE_MAX_CHARS: usize = 200;
const PAGE_TITLE_FETCH_TIMEOUT_MS: u64 = 650;
const PAGE_TITLE_MAX_BYTES: usize = 128 * 1024;
const PAGE_TITLE_SUCCESS_TTL_MS: u64 = 30_000;
const PAGE_TITLE_FAILURE_TTL_MS: u64 = 10_000;
const PAGE_TITLE_FETCH_CONCURRENCY: usize = 4;
const PAGE_TITLE_MAX_URLS_PER_SERVER: usize = 3;
const PAGE_TITLE_REDIRECT_LIMIT: usize = 3;
const PAGE_TITLE_CACHE_MAX: usize = 250;

const STOP_SIGNAL_SETTLE_MS: u64 = 450;
const STOP_STALE_MESSAGE: &str = "That local server is no longer running.";
const STOP_UNSTOPPABLE_MESSAGE: &str = "Synara cannot stop this process.";
const STOP_DISABLED_SIGNAL_MESSAGE: &str = "Synara cannot signal this process.";
const STOP_SIGNAL_SENT_MESSAGE: &str = "Stop signal sent; the process is still shutting down.";
const STOP_STOPPED_MESSAGE: &str = "Stopped.";
const STOP_SIGNAL_FAILURE_FALLBACK: &str = "Failed to stop the local server.";

fn apply_stoppability_fields(entry: &mut Value, is_stoppable: bool) {
    entry["isStoppable"] = json!(is_stoppable);
    if !is_stoppable {
        entry["stopDisabledReason"] = json!(STOP_DISABLED_SIGNAL_MESSAGE);
    }
}

fn unstoppable_stop_message(reason: Option<&str>) -> String {
    reason
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(STOP_UNSTOPPABLE_MESSAGE)
        .to_string()
}

fn settle_message(still_alive: bool) -> &'static str {
    if still_alive {
        STOP_SIGNAL_SENT_MESSAGE
    } else {
        STOP_STOPPED_MESSAGE
    }
}

fn signal_failure_message(detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        STOP_SIGNAL_FAILURE_FALLBACK.to_string()
    } else {
        detail.to_string()
    }
}

fn stop_result(pid: u32, stopped: bool, message: impl Into<String>) -> Value {
    json!({
        "pid": pid,
        "stopped": stopped,
        "message": message.into(),
    })
}

fn send_sigterm(pid: u32) -> Result<(), String> {
    match Command::new("/bin/kill").arg(pid.to_string()).output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(signal_failure_message(&String::from_utf8_lossy(
            &output.stderr,
        ))),
        Err(error) => Err(signal_failure_message(&error.to_string())),
    }
}

static META_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<meta\b[^>]*>").expect("meta tag pattern"));
static META_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:name|property)=["']?([^"'\s>]+)["']?"#).expect("meta name pattern")
});
static META_CONTENT_ATTR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcontent=").expect("meta content pattern"));
static TITLE_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<title\b[^>]*>(.*?)</title>").expect("title tag pattern"));
static STRIP_TAGS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[^>]*>").expect("tag strip pattern"));
static ENTITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)&(#x[0-9a-f]+|#\d+|amp|apos|gt|lt|nbsp|quot);").expect("entity pattern")
});
static WHITESPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("whitespace pattern"));

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn decode_html_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "apos" => Some("'".to_string()),
        "gt" => Some(">".to_string()),
        "lt" => Some("<".to_string()),
        "nbsp" => Some(" ".to_string()),
        "quot" => Some("\"".to_string()),
        _ if entity.starts_with("#x") => {
            let code_point = u32::from_str_radix(&entity[2..], 16).ok()?;
            if code_point <= 0x10_ffff {
                char::from_u32(code_point).map(|ch| ch.to_string())
            } else {
                None
            }
        }
        _ if entity.starts_with('#') => {
            let code_point = entity[1..].parse::<u32>().ok()?;
            if code_point <= 0x10_ffff {
                char::from_u32(code_point).map(|ch| ch.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn truncate_utf16(input: &str, max_units: usize) -> &str {
    let mut units = 0;
    let mut end = 0;
    for (index, ch) in input.char_indices() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        units += len;
        end = index + ch.len_utf8();
    }
    &input[..end]
}

/// Mirrors upstream `normalizePageTitle`: strip tags, decode the small entity
/// set, collapse whitespace, and cap at 200 UTF-16 code units with `...`.
fn normalize_page_title(input: &str) -> Option<String> {
    let stripped = STRIP_TAGS_RE.replace_all(input, " ");
    let decoded = ENTITY_RE.replace_all(stripped.as_ref(), |captures: &regex::Captures| {
        let matched = captures.get(0).map(|m| m.as_str()).unwrap_or("");
        let entity = captures
            .get(1)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        decode_html_entity(&entity).unwrap_or_else(|| matched.to_string())
    });
    let collapsed = WHITESPACE_RE.replace_all(decoded.as_ref(), " ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.encode_utf16().count() <= PAGE_TITLE_MAX_CHARS {
        Some(trimmed.to_string())
    } else {
        let prefix = truncate_utf16(trimmed, PAGE_TITLE_MAX_CHARS - 3);
        Some(format!("{}...", prefix.trim_end()))
    }
}

fn meta_content_attribute(raw_tag: &str) -> Option<String> {
    let matched = META_CONTENT_ATTR_RE.find(raw_tag)?;
    let rest = &raw_tag[matched.end()..];
    match rest.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let after_quote = &rest[quote.len_utf8()..];
            after_quote
                .find(quote)
                .map(|end| after_quote[..end].to_string())
        }
        Some(_) => {
            let end = rest
                .find(|ch: char| ch == '"' || ch == '\'' || ch.is_whitespace() || ch == '>')
                .unwrap_or(rest.len());
            (end > 0).then(|| rest[..end].to_string())
        }
        None => None,
    }
}

fn extract_meta_content(html: &str, names: &[&str]) -> Option<String> {
    for tag in META_TAG_RE.find_iter(html) {
        let raw_tag = tag.as_str();
        let Some(name_match) = META_NAME_RE.captures(raw_tag) else {
            continue;
        };
        let Some(name) = name_match.get(1) else {
            continue;
        };
        let name = name.as_str().to_ascii_lowercase();
        if !names.iter().any(|candidate| *candidate == name) {
            continue;
        }
        let content = meta_content_attribute(raw_tag).unwrap_or_default();
        if let Some(normalized) = normalize_page_title(&content) {
            return Some(normalized);
        }
    }
    None
}

/// Mirrors upstream `extractLocalServerPageTitle`: meta application-name /
/// og:title / twitter:title in document order take precedence over `<title>`.
fn extract_local_server_page_title(html: &str) -> Option<String> {
    if let Some(meta_title) =
        extract_meta_content(html, &["application-name", "og:title", "twitter:title"])
    {
        return Some(meta_title);
    }
    TITLE_TAG_RE
        .captures(html)
        .and_then(|captures| captures.get(1))
        .and_then(|title| normalize_page_title(title.as_str()))
}

fn parse_ipv4_host(host: &str) -> Option<[u8; 4]> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut bytes = [0u8; 4];
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value: u16 = part.parse().ok()?;
        if value > 255 {
            return None;
        }
        bytes[index] = value as u8;
    }
    Some(bytes)
}

fn is_local_page_title_host(hostname: &str) -> bool {
    let lowered = hostname.to_ascii_lowercase();
    let without_open = lowered.strip_prefix('[').unwrap_or(&lowered);
    let host = without_open.strip_suffix(']').unwrap_or(without_open);
    if host == "localhost" || host.ends_with(".localhost") || host == "::" || host == "::1" {
        return true;
    }
    if let Some(rest) = host.strip_prefix("::ffff:") {
        return is_local_page_title_host(rest);
    }
    if host.contains(':')
        && (host.starts_with("fc") || host.starts_with("fd") || host.starts_with("fe80:"))
    {
        return true;
    }
    let Some([first, second, _, _]) = parse_ipv4_host(host) else {
        return false;
    };
    first == 0
        || first == 10
        || first == 127
        || (first == 169 && second == 254)
        || (first == 172 && (16..=31).contains(&second))
        || (first == 192 && second == 168)
}

fn is_local_page_title_probe_url(value: &str) -> bool {
    let Ok(parsed) = Url::parse(value) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed
            .host_str()
            .is_some_and(is_local_page_title_host)
}

fn resolve_local_page_title_redirect(
    location: Option<&str>,
    current_url: &str,
) -> Option<String> {
    let location = location.filter(|value| !value.is_empty())?;
    let current = Url::parse(current_url).ok()?;
    let next = current.join(location).ok()?.to_string();
    is_local_page_title_probe_url(&next).then_some(next)
}

fn fetch_local_page_title_response(
    client: &reqwest::blocking::Client,
    url: &str,
    redirects_remaining: usize,
    timeout: Duration,
) -> Option<(reqwest::blocking::Response, Instant)> {
    if !is_local_page_title_probe_url(url) {
        return None;
    }
    let request_started = Instant::now();
    let response = client
        .get(url)
        .header("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1")
        .header("User-Agent", "SynaraLocalServerMonitor/1.0")
        .send()
        .ok()?;
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        if redirects_remaining == 0 {
            return None;
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok());
        let redirect_url = resolve_local_page_title_redirect(location, url)?;
        return fetch_local_page_title_response(
            client,
            &redirect_url,
            redirects_remaining - 1,
            timeout,
        );
    }
    Some((response, request_started + timeout))
}

fn read_page_title_body(response: reqwest::blocking::Response, deadline: Instant) -> Option<String> {
    let mut body = Vec::new();
    let mut limited = Read::take(response, PAGE_TITLE_MAX_BYTES as u64);
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        match limited.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                body.extend_from_slice(&chunk[..count]);
                if Instant::now() >= deadline {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let html = String::from_utf8_lossy(&body);
    let html = html.strip_prefix('\u{feff}').unwrap_or(&html);
    extract_local_server_page_title(html)
}

fn fetch_page_title_with_client(
    client: &reqwest::blocking::Client,
    url: &str,
    timeout: Duration,
) -> Option<String> {
    let (response, deadline) =
        fetch_local_page_title_response(client, url, PAGE_TITLE_REDIRECT_LIMIT, timeout)?;
    if !response.status().is_success() {
        return None;
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.is_empty()
        && !content_type.contains("text/html")
        && !content_type.contains("application/xhtml+xml")
    {
        return None;
    }
    read_page_title_body(response, deadline)
}

static PAGE_TITLE_HTTP_CLIENT: LazyLock<Option<reqwest::blocking::Client>> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(PAGE_TITLE_FETCH_TIMEOUT_MS))
        .no_proxy()
        .build()
        .ok()
});

fn fetch_page_title_from_url_inner_with_timeout(url: &str, timeout: Duration) -> Option<String> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .no_proxy()
        .build()
        .ok()?;
    fetch_page_title_with_client(&client, url, timeout)
}

fn fetch_page_title_from_url_inner(url: &str) -> Option<String> {
    let client = PAGE_TITLE_HTTP_CLIENT.as_ref()?;
    fetch_page_title_with_client(
        client,
        url,
        Duration::from_millis(PAGE_TITLE_FETCH_TIMEOUT_MS),
    )
}

/// `reqwest::blocking` panics when dropped inside a tokio runtime context, so a
/// direct call in that context hops to a dedicated OS thread. Enrichment worker
/// threads start outside the runtime and take the direct path.
fn fetch_page_title_from_url(url: &str) -> Option<String> {
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(|| fetch_page_title_from_url_inner(url))
                .join()
                .ok()
                .flatten()
        })
    } else {
        fetch_page_title_from_url_inner(url)
    }
}

#[derive(Clone)]
struct CachedPageTitle {
    title: Option<String>,
    expires_at_ms: u64,
}

#[derive(Default)]
struct PageTitleCache {
    entries: HashMap<String, CachedPageTitle>,
    order: VecDeque<String>,
}

impl PageTitleCache {
    fn new() -> Self {
        Self::default()
    }

    fn get(&self, url: &str, now_ms: u64) -> Option<Option<String>> {
        let entry = self.entries.get(url)?;
        (entry.expires_at_ms > now_ms).then(|| entry.title.clone())
    }

    fn store(&mut self, url: &str, title: Option<String>, now_ms: u64) {
        let ttl = if title.as_deref().is_some_and(|title| !title.is_empty()) {
            PAGE_TITLE_SUCCESS_TTL_MS
        } else {
            PAGE_TITLE_FAILURE_TTL_MS
        };
        if !self.entries.contains_key(url) {
            self.order.push_back(url.to_string());
        }
        self.entries.insert(
            url.to_string(),
            CachedPageTitle {
                title,
                expires_at_ms: now_ms.saturating_add(ttl),
            },
        );
        while self.entries.len() > PAGE_TITLE_CACHE_MAX {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if oldest == url {
                self.order.push_front(oldest);
                break;
            }
            self.entries.remove(&oldest);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

static PAGE_TITLE_CACHE: LazyLock<Mutex<PageTitleCache>> =
    LazyLock::new(|| Mutex::new(PageTitleCache::new()));

struct PageTitleInFlight {
    result: Mutex<Option<Option<String>>>,
    ready: Condvar,
}

static PAGE_TITLE_IN_FLIGHT: LazyLock<Mutex<HashMap<String, Arc<PageTitleInFlight>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn resolve_page_title_from_url_with(
    url: &str,
    fetch: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Option<String> {
    if let Ok(cache) = PAGE_TITLE_CACHE.lock() {
        if let Some(title) = cache.get(url, now_unix_ms()) {
            return title;
        }
    }

    let (flight, is_owner) = {
        let mut in_flight = PAGE_TITLE_IN_FLIGHT.lock().ok()?;
        if let Some(existing) = in_flight.get(url) {
            (existing.clone(), false)
        } else {
            let flight = Arc::new(PageTitleInFlight {
                result: Mutex::new(None),
                ready: Condvar::new(),
            });
            in_flight.insert(url.to_string(), flight.clone());
            (flight, true)
        }
    };

    if is_owner {
        let cached = PAGE_TITLE_CACHE
            .lock()
            .ok()
            .and_then(|cache| cache.get(url, now_unix_ms()));
        let title = match cached {
            Some(title) => title,
            None => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch(url)))
                .unwrap_or(None),
        };
        if let Ok(mut cache) = PAGE_TITLE_CACHE.lock() {
            cache.store(url, title.clone(), now_unix_ms());
        }
        if let Ok(mut in_flight) = PAGE_TITLE_IN_FLIGHT.lock() {
            in_flight.remove(url);
        }
        if let Ok(mut result) = flight.result.lock() {
            *result = Some(title.clone());
            flight.ready.notify_all();
        }
        return title;
    }

    let mut result = flight.result.lock().ok()?;
    loop {
        if let Some(title) = result.clone() {
            return title;
        }
        result = flight.ready.wait(result).ok()?;
    }
}

#[cfg(test)]
fn resolve_page_title_from_url(url: &str) -> Option<String> {
    let fetch: &(dyn Fn(&str) -> Option<String> + Sync) = &fetch_page_title_from_url;
    resolve_page_title_from_url_with(url, fetch)
}

fn candidate_page_title_urls(urls: impl IntoIterator<Item = Option<String>>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for url in urls.into_iter().flatten() {
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        candidates.push(url);
        if candidates.len() >= PAGE_TITLE_MAX_URLS_PER_SERVER {
            break;
        }
    }
    candidates
}

/// Expo probes only when started for web; Metro never probes. Uses the
/// lineage-only detection args, never the public/redacted arguments.
fn allows_page_title_probe(command: &str, display_name: &str, detection_args: &str) -> bool {
    if display_name == "Expo" || is_expo_dev_server_command(command, detection_args) {
        return tokenize_command_line(detection_args)
            .iter()
            .any(|token| token == "--web");
    }
    display_name != "Metro" && !is_metro_dev_server_command(command, detection_args)
}

fn first_resolved_page_title<F>(urls: &[String], mut fetch: F) -> Option<String>
where
    F: FnMut(&str) -> Option<String>,
{
    for url in urls {
        if let Some(title) = fetch(url) {
            if !title.is_empty() {
                return Some(title);
            }
        }
    }
    None
}

fn map_indices_with_concurrency<R, F>(count: usize, limit: usize, mapper: &F) -> Vec<R>
where
    R: Send + Default,
    F: Fn(usize) -> R + Sync,
{
    if count == 0 {
        return Vec::new();
    }
    let workers = limit.max(1).min(count);
    let slots: Vec<Mutex<Option<R>>> = (0..count).map(|_| Mutex::new(None)).collect();
    let next_index = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next_index.fetch_add(1, Ordering::SeqCst);
                if index >= count {
                    break;
                }
                let value = mapper(index);
                if let Ok(mut slot) = slots[index].lock() {
                    *slot = Some(value);
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .ok()
                .flatten()
                .unwrap_or_default()
        })
        .collect()
}

struct PageTitleProbeTarget {
    server_index: usize,
    urls: Vec<String>,
}

fn enrich_page_titles_with(
    servers: &mut [Value],
    targets: &[PageTitleProbeTarget],
    fetch: &(dyn Fn(&str) -> Option<String> + Sync),
) {
    if targets.is_empty() {
        return;
    }
    let results: Vec<Option<String>> = map_indices_with_concurrency(
        targets.len(),
        PAGE_TITLE_FETCH_CONCURRENCY,
        &|index| {
            let target = &targets[index];
            first_resolved_page_title(&target.urls, |url| {
                resolve_page_title_from_url_with(url, fetch)
            })
        },
    );
    for (target, title) in targets.iter().zip(results) {
        if let Some(title) = title {
            if let Some(entry) = servers.get_mut(target.server_index) {
                entry["pageTitle"] = json!(title);
            }
        }
    }
}

/// A classified local-server row, shared by `listLocalServers` and stop
/// revalidation so stop cannot signal a pid/port pair that listing would have
/// excluded (ignored daemons, app internals, generic non-dev port holders).
/// Mirrors upstream `toServerProcess` / `buildLocalServerProcesses`.
struct LocalServerRow {
    id: String,
    pid: u32,
    ppid: Option<u32>,
    command: String,
    display_name: &'static str,
    public_args: String,
    ports: Vec<u32>,
    addresses: Vec<Value>,
    candidate_urls: Vec<String>,
    detection_args: String,
    cwd: Option<String>,
    is_stoppable: bool,
}

impl LocalServerRow {
    fn to_json(&self) -> Value {
        let mut entry = json!({
            "id": self.id.clone(),
            "pid": self.pid,
            "command": self.command.clone(),
            "displayName": self.display_name,
            "args": self.public_args.clone(),
            "ports": self.ports.clone(),
            "addresses": self.addresses.clone(),
        });
        apply_stoppability_fields(&mut entry, self.is_stoppable);
        if let Some(ppid) = self.ppid.filter(|ppid| *ppid > 0) {
            entry["ppid"] = json!(ppid);
        }
        if let Some(cwd) = &self.cwd {
            entry["cwd"] = json!(cwd);
        }
        entry
    }
}

fn build_local_server_rows_with<F>(
    self_pid: u32,
    listener_map: BTreeMap<u32, Proc>,
    table: &ProcTable,
    is_signalable: F,
) -> Vec<LocalServerRow>
where
    F: Fn(u32) -> bool,
{
    let mut rows = Vec::new();
    for (pid, proc_) in listener_map {
        if pid == self_pid || proc_.addresses.is_empty() {
            continue;
        }
        let mut seen = HashSet::new();
        let mut raw_addresses = proc_.addresses.clone();
        raw_addresses.retain(|(host, port, family)| seen.insert((*family, host.clone(), *port)));
        raw_addresses.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then_with(|| localeish_host_compare(&left.0, &right.0))
        });
        let mut ports: Vec<u32> = raw_addresses.iter().map(|a| a.1).collect();
        ports.sort_unstable();
        ports.dedup();
        let mut addresses = Vec::with_capacity(raw_addresses.len());
        let mut address_urls = Vec::with_capacity(raw_addresses.len());
        for (host, port, family) in &raw_addresses {
            let url = address_url(host, *port);
            addresses.push(json!({
                "host": host,
                "port": port,
                "family": family,
                "url": url,
            }));
            address_urls.push(url);
        }
        let candidate_urls = candidate_page_title_urls(address_urls);
        let (ppid, args) = table.info(pid);
        let args = if args.trim().is_empty() {
            proc_.command.clone()
        } else {
            args
        };
        // Classify with the lineage so a generic port-holding child is attributed
        // to the dev tool that spawned it. Non-dev and app-internal listeners are
        // excluded here, which is what prevents ordinary ports from being listed
        // (and then over-attributed to a project) as stray dev servers.
        let detection_args = table
            .lineage_command_lines(pid)
            .unwrap_or_else(|| args.clone());
        if is_ignored_local_server_process(&proc_.command, &detection_args, &ports) {
            continue;
        }
        let Some(display_name) = detect_dev_server_kind_from_text(&proc_.command, &detection_args)
        else {
            continue;
        };
        let public_args = public_local_server_args(&args);
        let cwd = table.cwd_with_lineage(pid);
        let id = format!(
            "{}:{}",
            pid,
            ports
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        );
        let is_stoppable = is_signalable(pid);
        rows.push(LocalServerRow {
            id,
            pid,
            ppid,
            command: proc_.command,
            display_name,
            public_args,
            ports,
            addresses,
            candidate_urls,
            detection_args,
            cwd,
            is_stoppable,
        });
    }
    rows.sort_by(|left, right| {
        let left_port = left.ports.first().copied().unwrap_or(0);
        let right_port = right.ports.first().copied().unwrap_or(0);
        left_port.cmp(&right_port).then_with(|| left.pid.cmp(&right.pid))
    });
    rows
}

fn build_local_server_rows() -> Vec<LocalServerRow> {
    if cfg!(windows) {
        return Vec::new();
    }
    let self_pid = std::process::id();
    let listener_map = listeners();
    let listener_pids: Vec<u32> = listener_map.keys().copied().collect();
    let table = ProcTable::load(&listener_pids);
    build_local_server_rows_with(self_pid, listener_map, &table, is_process_signalable)
}

fn find_local_server_row<'a>(
    rows: &'a [LocalServerRow],
    pid: u32,
    port: u32,
) -> Option<&'a LocalServerRow> {
    rows.iter()
        .find(|row| row.pid == pid && row.ports.contains(&port))
}

fn page_title_probe_targets(rows: &[LocalServerRow]) -> Vec<PageTitleProbeTarget> {
    let mut targets = Vec::new();
    for (server_index, row) in rows.iter().enumerate() {
        if !row.candidate_urls.is_empty()
            && allows_page_title_probe(&row.command, row.display_name, &row.detection_args)
        {
            targets.push(PageTitleProbeTarget {
                server_index,
                urls: row.candidate_urls.clone(),
            });
        }
    }
    targets
}

pub fn list_local_servers() -> Result<Value, WsErr> {
    // Upstream reads listeners only through `lsof`/`ps`, which do not exist on
    // Windows; the monitor is inert there rather than guessing from netstat.
    if cfg!(windows) {
        return Ok(json!({ "generatedAt": iso_now(), "servers": [] }));
    }
    let rows = build_local_server_rows();
    let probe_targets = page_title_probe_targets(&rows);
    let mut servers: Vec<Value> = rows.iter().map(LocalServerRow::to_json).collect();
    let fetch: &(dyn Fn(&str) -> Option<String> + Sync) = &fetch_page_title_from_url;
    enrich_page_titles_with(&mut servers, &probe_targets, fetch);
    Ok(json!({ "generatedAt": iso_now(), "servers": servers }))
}

/// Core stop pipeline shared by the RPC handler and focused tests. Mirrors
/// upstream `stopLocalServer` with a prevalidated target: reuse the classified
/// row's ppid/cwd for tracked reconciliation instead of recomputing a divergent
/// listener target.
fn stop_local_server_target_with<Signal, Reconcile, Settle, Alive>(
    pid: u32,
    target: Option<&LocalServerRow>,
    signal: Signal,
    reconcile: Reconcile,
    settle: Settle,
    alive: Alive,
) -> Value
where
    Signal: FnOnce(u32) -> Result<(), String>,
    Reconcile: FnOnce(u32, Option<u32>, Option<&str>),
    Settle: FnOnce(),
    Alive: FnOnce(u32) -> bool,
{
    let Some(target) = target else {
        return stop_result(pid, false, STOP_STALE_MESSAGE);
    };
    if !target.is_stoppable {
        return stop_result(
            pid,
            false,
            unstoppable_stop_message(Some(STOP_DISABLED_SIGNAL_MESSAGE)),
        );
    }
    let signal_result = signal(pid);
    reconcile(pid, target.ppid, target.cwd.as_deref());
    if let Err(message) = signal_result {
        return stop_result(pid, false, message);
    }
    settle();
    let still_alive = alive(pid);
    stop_result(pid, !still_alive, settle_message(still_alive))
}

pub fn stop_local_server(payload: &Value) -> Result<Value, WsErr> {
    let pid = payload
        .get("pid")
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .ok_or_else(|| err("pid is required"))? as u32;
    let port = payload
        .get("port")
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .ok_or_else(|| err("port is required"))? as u32;
    if pid == std::process::id() {
        return Ok(stop_result(pid, false, STOP_STALE_MESSAGE));
    }
    // No listener can be attributed on Windows because the monitor is inert
    // there; refuse without probing for a Unix-only `lsof`.
    if cfg!(windows) {
        return Ok(stop_result(pid, false, STOP_STALE_MESSAGE));
    }
    // Revalidate against the same classified rows that `listLocalServers`
    // produces, so ignored/non-dev raw port holders cannot be signaled merely
    // because they own the port.
    let rows = build_local_server_rows();
    let target = find_local_server_row(&rows, pid, port);
    Ok(stop_local_server_target_with(
        pid,
        target,
        send_sigterm,
        |pid, ppid, cwd| {
            crate::projects_devserver::stop_tracked_dev_server_for_local_server(
                pid, ppid, cwd,
            );
        },
        || std::thread::sleep(Duration::from_millis(STOP_SIGNAL_SETTLE_MS)),
        is_process_alive,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        LocalServerRow, PAGE_TITLE_FETCH_TIMEOUT_MS, PageTitleCache, PageTitleProbeTarget, Proc,
        ProcTable, STOP_SIGNAL_SENT_MESSAGE, STOP_SIGNAL_SETTLE_MS, STOP_STALE_MESSAGE,
        STOP_STOPPED_MESSAGE, address_url, allows_page_title_probe, apply_stoppability_fields,
        build_local_server_rows_with, candidate_page_title_urls, detect_dev_server_kind_from_text,
        enrich_page_titles_with, extract_local_server_page_title, fetch_page_title_from_url,
        fetch_page_title_from_url_inner_with_timeout, find_local_server_row,
        first_resolved_page_title, is_ignored_local_server_process, is_local_page_title_host,
        is_local_page_title_probe_url, localeish_host_compare, map_indices_with_concurrency,
        normalize_command_name, normalize_page_title, page_title_probe_targets,
        parse_lsof_cwd_output, parse_lsof_tcp_listen_output, parse_process_info,
        public_local_server_args, read_process_cwd_with_lineage_with,
        read_process_info_with_ancestors_with, resolve_local_page_title_redirect,
        resolve_page_title_from_url, settle_message, signal_failure_message, stop_local_server,
        stop_local_server_target_with, tokenize_command_line, unstoppable_stop_message,
    };
    use serde_json::json;
    use std::cell::Cell;
    use std::collections::{BTreeMap, HashMap};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn dev_kind_detection_matches_upstream_tool_labels() {
        assert_eq!(
            detect_dev_server_kind_from_text("node", "node /repo/node_modules/.bin/vite"),
            Some("Vite")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("node", "next dev --port 3000"),
            Some("Next.js")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("next", "next build"),
            None,
            "the `next` label only applies to `next dev`"
        );
        assert_eq!(
            detect_dev_server_kind_from_text("expo", "expo start --web"),
            Some("Expo")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("node", "react-native start"),
            Some("Metro")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("bun", "bun run dev"),
            Some("Dev Server")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("python3", "python3 -m http.server 8000"),
            Some("Python")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("python", "python manage.py runserver"),
            Some("Django")
        );
        assert_eq!(
            detect_dev_server_kind_from_text("node", "node server.js"),
            None,
            "a plain node HTTP process is not a recognized dev server"
        );
    }

    #[test]
    fn ignored_processes_cover_system_database_and_app_internals() {
        assert!(is_ignored_local_server_process("node", "vite", &[80]));
        assert!(is_ignored_local_server_process(
            "postgres",
            "postgres -D /data",
            &[5432]
        ));
        assert!(is_ignored_local_server_process(
            "redis-server",
            "redis-server *:6379",
            &[6379]
        ));
        assert!(is_ignored_local_server_process(
            "node",
            "node --type=renderer partial",
            &[5173]
        ));
        assert!(is_ignored_local_server_process(
            "Slack Helper (Renderer)",
            "Slack Helper (Renderer)",
            &[5173]
        ));
        assert!(is_ignored_local_server_process("synara", "synara", &[5173]));
        assert!(is_ignored_local_server_process(
            "synara-shell",
            "synara-shell",
            &[5173]
        ));
        assert!(!is_ignored_local_server_process(
            "node",
            "node /repo/node_modules/.bin/vite",
            &[5173]
        ));
    }

    #[test]
    fn command_names_use_token_basename_without_js_extension() {
        assert_eq!(
            normalize_command_name("node", "/usr/local/bin/vite.js --host"),
            "vite"
        );
        assert_eq!(
            normalize_command_name("node", "\"/Applications/My App/bin/next\" dev"),
            "next"
        );
        assert_eq!(normalize_command_name("bun", ""), "bun");
        assert_eq!(
            tokenize_command_line("\"/Applications/My App/bin/node\" --inspect 'x y'"),
            vec![
                "/Applications/My App/bin/node".to_string(),
                "--inspect".to_string(),
                "x y".to_string(),
            ]
        );
    }

    #[test]
    fn listener_address_url_matches_upstream_localhost_rules() {
        assert_eq!(
            address_url("*", 5173).as_deref(),
            Some("http://localhost:5173")
        );
        assert_eq!(
            address_url("0.0.0.0", 4173).as_deref(),
            Some("http://localhost:4173")
        );
        assert_eq!(
            address_url("::", 3000).as_deref(),
            Some("http://localhost:3000")
        );
        assert_eq!(
            address_url("127.0.0.1", 8080).as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            address_url("::1", 8080).as_deref(),
            Some("http://[::1]:8080")
        );
        assert_eq!(address_url("*", 0), None);
    }

    #[test]
    fn public_local_server_args_redact_secrets_and_cap_process_table_output() {
        let raw = "node /repo/node_modules/.bin/vite --api-key supersecret --host 127.0.0.1";
        let public = public_local_server_args(raw);
        assert!(!public.contains("supersecret"));
        assert!(public.contains("--api-key [redacted]"));
        assert_eq!(detect_dev_server_kind_from_text("node", raw), Some("Vite"));

        assert_eq!(
            public_local_server_args(
                "docker run -e APP_PASSWORD=correct horse image --verbose"
            ),
            "docker run -e APP_PASSWORD=[redacted]"
        );

        let long_args = format!("bash -c {}", "x".repeat(1_200));
        assert_eq!(public_local_server_args(&long_args).chars().count(), 1_000);
    }

    struct TestResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
        delay_ms: u64,
    }

    impl TestResponse {
        fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
                delay_ms: 0,
            }
        }

        fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }

        fn delay(mut self, delay_ms: u64) -> Self {
            self.delay_ms = delay_ms;
            self
        }
    }

    fn serve_connection(
        mut stream: TcpStream,
        handler: &(dyn Fn(&str) -> TestResponse + Send + Sync),
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    buffer.extend_from_slice(&chunk[..count]);
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n")
                        || buffer.len() > 64 * 1024
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let request = String::from_utf8_lossy(&buffer);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let response = handler(path);
        if response.delay_ms > 0 {
            thread::sleep(Duration::from_millis(response.delay_ms));
        }
        let reason = match response.status {
            200 => "OK",
            302 => "Found",
            404 => "Not Found",
            _ => "Status",
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            response.status,
            reason,
            response.body.len()
        );
        for (name, value) in &response.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(response.body.as_bytes());
        let _ = stream.flush();
    }

    struct TestServer {
        url: String,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> TestResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let address = listener.local_addr().expect("test server address");
            listener.set_nonblocking(true).expect("nonblocking listener");
            let hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let handler = Arc::new(handler);
            let hits_thread = hits.clone();
            let stop_thread = stop.clone();
            let handle = thread::spawn(move || {
                while !stop_thread.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            hits_thread.fetch_add(1, Ordering::SeqCst);
                            serve_connection(stream, handler.as_ref());
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("http://127.0.0.1:{}", address.port()),
                hits,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self) -> &str {
            &self.url
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn page_title_prefers_meta_tags_and_decodes_entities() {
        assert_eq!(
            extract_local_server_page_title(
                r#"<html><head><title>Fallback Title</title><meta property="og:title" content="OG &amp; Title"></head>"#
            ),
            Some("OG & Title".to_string())
        );
        assert_eq!(
            extract_local_server_page_title(
                r#"<meta name="application-name" content="App Name"><meta property="og:title" content="OG">"#
            ),
            Some("App Name".to_string())
        );
        assert_eq!(
            extract_local_server_page_title(
                r#"<meta name='twitter:title' content='Tweet &quot;Title&quot;'><title>Fallback</title>"#
            ),
            Some("Tweet \"Title\"".to_string())
        );
        assert_eq!(
            extract_local_server_page_title(r#"<meta name=application-name content=Unquoted>"#),
            Some("Unquoted".to_string())
        );
        assert_eq!(
            extract_local_server_page_title(
                r#"<title>  Hello <span>World</span> &amp; &#x2014; &#8212; &#x1F600; &nbsp; &lt;tag&gt;  </title>"#
            ),
            Some("Hello World & — — 😀 <tag>".to_string())
        );
        assert_eq!(
            extract_local_server_page_title(
                r#"<meta name="og:title" content=""><title>Fallback</title>"#
            ),
            Some("Fallback".to_string())
        );
        assert_eq!(
            extract_local_server_page_title("<title>   </title>"),
            None
        );
        assert_eq!(
            extract_local_server_page_title("<html><body>No title</body></html>"),
            None
        );
    }

    #[test]
    fn page_title_caps_at_200_utf16_code_units_with_ellipsis() {
        let exact = "a".repeat(200);
        assert_eq!(normalize_page_title(&exact), Some(exact));
        let truncated = normalize_page_title(&"a".repeat(201)).expect("truncated title");
        assert_eq!(truncated, format!("{}...", "a".repeat(197)));
        assert_eq!(truncated.encode_utf16().count(), 200);

        let truncated = normalize_page_title(&"😀".repeat(101)).expect("truncated emoji title");
        assert_eq!(truncated, format!("{}...", "😀".repeat(98)));
        assert!(truncated.encode_utf16().count() <= 200);

        let trimmed = normalize_page_title(&format!("{}   tail", "b".repeat(196)))
            .expect("trimmed title");
        assert_eq!(trimmed, format!("{}...", "b".repeat(196)));
    }

    #[test]
    fn local_page_title_guard_allows_only_local_and_private_hosts() {
        for host in [
            "localhost",
            "foo.localhost",
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "[::1]",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_local_page_title_host(host), "expected local host: {host}");
        }
        for host in [
            "example.com",
            "8.8.8.8",
            "172.32.0.1",
            "172.15.0.1",
            "192.169.1.1",
            "169.253.1.1",
            "1.1.1.1",
            "2001:db8::1",
        ] {
            assert!(
                !is_local_page_title_host(host),
                "expected non-local host: {host}"
            );
        }
        assert!(is_local_page_title_probe_url("http://127.0.0.1:5173/"));
        assert!(is_local_page_title_probe_url("https://localhost:8443/app"));
        assert!(is_local_page_title_probe_url("http://[::1]:5173/"));
        assert!(!is_local_page_title_probe_url("https://example.com/"));
        assert!(!is_local_page_title_probe_url("ftp://localhost/"));
        assert!(!is_local_page_title_probe_url("not a url"));
    }

    #[test]
    fn redirect_resolution_keeps_local_targets_only() {
        assert_eq!(
            resolve_local_page_title_redirect(Some("/app"), "http://127.0.0.1:59173/"),
            Some("http://127.0.0.1:59173/app".to_string())
        );
        assert_eq!(
            resolve_local_page_title_redirect(
                Some("http://localhost:3000/x"),
                "http://127.0.0.1:59173/"
            ),
            Some("http://localhost:3000/x".to_string())
        );
        assert_eq!(
            resolve_local_page_title_redirect(Some("https://example.com/"), "http://127.0.0.1:1/"),
            None
        );
        assert_eq!(
            resolve_local_page_title_redirect(Some("//example.com/x"), "http://127.0.0.1:1/"),
            None
        );
        assert_eq!(
            resolve_local_page_title_redirect(None, "http://127.0.0.1:1/"),
            None
        );
        assert_eq!(
            resolve_local_page_title_redirect(Some(""), "http://127.0.0.1:1/"),
            None
        );
    }

    #[test]
    fn page_title_cache_uses_success_and_failure_ttls_and_caps_entries() {
        let mut cache = PageTitleCache::new();
        cache.store("http://localhost:1/ok", Some("Title".to_string()), 1_000);
        assert_eq!(
            cache.get("http://localhost:1/ok", 1_000 + 29_999),
            Some(Some("Title".to_string()))
        );
        assert_eq!(cache.get("http://localhost:1/ok", 1_000 + 30_000), None);

        cache.store("http://localhost:1/fail", None, 1_000);
        assert_eq!(cache.get("http://localhost:1/fail", 1_000 + 9_999), Some(None));
        assert_eq!(cache.get("http://localhost:1/fail", 1_000 + 10_000), None);
        assert_eq!(cache.get("http://localhost:1/missing", 1_000), None);

        let mut capped = PageTitleCache::new();
        for index in 0..300u32 {
            capped.store(
                &format!("http://localhost:{}/", index + 1),
                Some(format!("Title {index}")),
                5_000,
            );
        }
        assert_eq!(capped.len(), 250);
        assert_eq!(capped.get("http://localhost:1/", 6_000), None);
        assert_eq!(capped.get("http://localhost:50/", 6_000), None);
        assert_eq!(
            capped.get("http://localhost:51/", 6_000),
            Some(Some("Title 50".to_string()))
        );
        assert_eq!(
            capped.get("http://localhost:300/", 6_000),
            Some(Some("Title 299".to_string()))
        );
    }

    #[test]
    fn page_title_candidates_dedupe_and_cap_at_three_urls() {
        let urls = candidate_page_title_urls([
            Some("http://localhost:1/".to_string()),
            None,
            Some("http://localhost:1/".to_string()),
            Some("http://localhost:2/".to_string()),
            Some("http://localhost:3/".to_string()),
            Some("http://localhost:4/".to_string()),
        ]);
        assert_eq!(
            urls,
            vec![
                "http://localhost:1/".to_string(),
                "http://localhost:2/".to_string(),
                "http://localhost:3/".to_string(),
            ]
        );

        let mut seen = Vec::new();
        let title = first_resolved_page_title(&urls, |url| {
            seen.push(url.to_string());
            (url == "http://localhost:2/").then(|| "Second".to_string())
        });
        assert_eq!(title, Some("Second".to_string()));
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn page_title_probe_skips_metro_and_expo_without_web_but_uses_lineage_args() {
        assert!(!allows_page_title_probe(
            "node",
            "Metro",
            "node ./node_modules/metro/src/index.js"
        ));
        assert!(!allows_page_title_probe(
            "node",
            "Expo",
            "node ./node_modules/@expo/cli/build/bin/cli start"
        ));
        assert!(allows_page_title_probe(
            "node",
            "Expo",
            "node ./node_modules/@expo/cli/build/bin/cli start --web"
        ));
        assert!(allows_page_title_probe(
            "node",
            "Vite",
            "node ./node_modules/.bin/vite"
        ));
        assert!(allows_page_title_probe(
            "node",
            "Expo",
            "node generic-listener.js bunx expo start --web"
        ));
        assert!(!allows_page_title_probe(
            "node",
            "Expo",
            "node generic-listener.js bunx expo start"
        ));
    }

    #[test]
    fn page_title_mapping_honors_concurrency_limit() {
        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let results = map_indices_with_concurrency(12, 4, &|index| {
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(current, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(15));
            active.fetch_sub(1, Ordering::SeqCst);
            Some(index)
        });
        assert_eq!(results, (0..12).map(Some).collect::<Vec<_>>());
        assert!(max_active.load(Ordering::SeqCst) <= 4);
        assert!(max_active.load(Ordering::SeqCst) >= 1);
    }

    #[test]
    fn page_title_fetch_reads_local_html_and_limits_redirects() {
        let server = TestServer::start(|path| match path {
            "/s0" => TestResponse::new(302, "").header("Location", "/s1"),
            "/s1" => TestResponse::new(302, "").header("Location", "/s2"),
            "/s2" => TestResponse::new(302, "").header("Location", "/s3"),
            "/s3" => TestResponse::new(200, "<title>Redirected &amp; Local</title>")
                .header("Content-Type", "text/html; charset=utf-8"),
            "/r0" => TestResponse::new(302, "").header("Location", "/r1"),
            "/r1" => TestResponse::new(302, "").header("Location", "/r2"),
            "/r2" => TestResponse::new(302, "").header("Location", "/r3"),
            "/r3" => TestResponse::new(302, "").header("Location", "/r4"),
            "/r4" => TestResponse::new(200, "<title>Too Deep</title>")
                .header("Content-Type", "text/html"),
            "/external" => TestResponse::new(302, "").header("Location", "https://example.com/"),
            "/json" => TestResponse::new(200, "<title>Not HTML</title>")
                .header("Content-Type", "application/json"),
            "/early" => TestResponse::new(200, format!("<title>Early</title>{}", "x".repeat(140_000)))
                .header("Content-Type", "text/html"),
            "/late" => TestResponse::new(
                200,
                format!("{}<title>Late</title>", "x".repeat(131_072)),
            )
            .header("Content-Type", "text/html"),
            _ => TestResponse::new(404, "<title>Missing</title>"),
        });

        assert_eq!(
            fetch_page_title_from_url(&format!("{}/s0", server.url())),
            Some("Redirected & Local".to_string())
        );
        assert_eq!(
            fetch_page_title_from_url(&format!("{}/r0", server.url())),
            None
        );
        assert_eq!(
            fetch_page_title_from_url(&format!("{}/external", server.url())),
            None
        );
        assert_eq!(
            fetch_page_title_from_url(&format!("{}/json", server.url())),
            None
        );
        assert_eq!(
            fetch_page_title_from_url(&format!("{}/early", server.url())),
            Some("Early".to_string())
        );
        assert_eq!(
            fetch_page_title_from_url(&format!("{}/late", server.url())),
            None
        );
    }

    #[test]
    fn page_title_resolution_dedupes_in_flight_url_probes() {
        let server = TestServer::start(|_| {
            TestResponse::new(200, "<title>In Flight</title>")
                .header("Content-Type", "text/html")
                .delay(150)
        });
        let url = format!("{}/", server.url());
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let url = url.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    resolve_page_title_from_url(&url)
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(
                handle.join().expect("probe thread"),
                Some("In Flight".to_string())
            );
        }
        assert_eq!(
            server.hits(),
            1,
            "concurrent probes of one URL must share a single in-flight fetch"
        );
    }

    #[test]
    fn process_info_batch_parses_rows_and_keeps_command_spaces() {
        let rows = parse_process_info(
            "  12095  12094 next-server (v16.2.3)\n\
             12094  12064 node /repo/node_modules/.bin/next dev\n\
             malformed line\n\
             123 0\n",
        );
        assert_eq!(
            rows.get(&12095),
            Some(&(Some(12094), "next-server (v16.2.3)".to_string()))
        );
        assert_eq!(
            rows.get(&12094),
            Some(&(
                Some(12064),
                "node /repo/node_modules/.bin/next dev".to_string()
            ))
        );
        assert_eq!(rows.len(), 2, "malformed and command-less rows are ignored");
    }

    #[test]
    fn cwd_batch_keeps_first_non_empty_path_and_ignores_malformed_pids() {
        let cwds = parse_lsof_cwd_output(
            ["px", "n/ignored", "p789", "n/Users/dev/web", "n/Users/dev/other", "p0", "n/nope"]
                .join("\n")
                .as_str(),
        );
        assert_eq!(cwds.get(&789), Some(&"/Users/dev/web".to_string()));
        assert_eq!(cwds.len(), 1);
    }

    #[test]
    fn lsof_tcp_listen_parser_groups_fields_and_labels_families() {
        let output = [
            "p123",
            "cnode",
            "f12",
            "PTCP",
            "n127.0.0.1:5173",
            "f13",
            "PTCP",
            "n[::1]:5173",
            "p456",
            "cPython",
            "f9",
            "PTCP",
            "n*:8000",
        ]
        .join("\n");
        let listeners = parse_lsof_tcp_listen_output(&output);
        let node = listeners.get(&123).expect("pid 123 listener");
        assert_eq!(node.command, "node");
        assert_eq!(
            node.addresses,
            vec![
                ("127.0.0.1".to_string(), 5173, "tcp4"),
                ("::1".to_string(), 5173, "tcp6"),
            ]
        );
        let python = listeners.get(&456).expect("pid 456 listener");
        assert_eq!(python.command, "Python");
        assert_eq!(python.addresses, vec![("*".to_string(), 8000, "tcp")]);
        assert_eq!(listeners.len(), 2);
    }

    #[test]
    fn lsof_tcp_listen_parser_strips_listen_suffix_and_validates_ports() {
        let output = [
            "p10",
            "cvite",
            "PTCP",
            "n127.0.0.1:5173 (LISTEN)",
            "PTCP",
            "n*:3000   (listen)",
            "PTCP",
            "n:8080",
            "PTCP",
            "n[::1]:5174 (LISTEN)",
            "PTCP",
            "n[::]:65535",
            "PTCP",
            "n::1:9000",
            "PTCP",
            "n0.0.0.0:0",
            "PTCP",
            "n0.0.0.0:65536",
            "PTCP",
            "n0.0.0.0:",
            "PTCP",
            "n0.0.0.0:8000abc",
            "PTCP",
            "n[::1]:0",
            "PTCP",
            "n[::1]:70000",
        ]
        .join("\n");
        let listeners = parse_lsof_tcp_listen_output(&output);
        let vite = listeners.get(&10).expect("pid 10 listener");
        assert_eq!(vite.command, "vite");
        assert_eq!(
            vite.addresses,
            vec![
                ("127.0.0.1".to_string(), 5173, "tcp4"),
                ("*".to_string(), 3000, "tcp"),
                ("*".to_string(), 8080, "tcp"),
                ("::1".to_string(), 5174, "tcp6"),
                ("::".to_string(), 65535, "tcp6"),
                ("::1".to_string(), 9000, "tcp6"),
            ]
        );
    }

    #[test]
    fn lsof_tcp_listen_parser_excludes_malformed_rows_and_resets_groups() {
        let output = [
            "p0",
            "cvite",
            "PTCP",
            "n127.0.0.1:8000",
            "pnotapid",
            "cghost",
            "PTCP",
            "n127.0.0.1:8001",
            "p",
            "n127.0.0.1:8002",
            "p55",
            "c  first  ",
            "PTCP",
            "n127.0.0.1:5000",
            "p66",
            "PTCP",
            "n127.0.0.1:6000",
            "n",
            "xwhatever",
            "PTCP",
            "nmissing-port",
            "p1",
            "cnode",
            "PTCP",
            "n127.0.0.1:7000",
        ]
        .join("\n");
        let listeners = parse_lsof_tcp_listen_output(&output);
        assert!(!listeners.contains_key(&0));
        assert_eq!(listeners.get(&1).expect("pid 1 listener").command, "node");
        let p55 = listeners.get(&55).expect("pid 55 listener");
        assert_eq!(p55.command, "first");
        assert_eq!(p55.addresses, vec![("127.0.0.1".to_string(), 5000, "tcp4")]);
        let p66 = listeners.get(&66).expect("pid 66 listener");
        assert_eq!(p66.command, "unknown");
        assert_eq!(p66.addresses, vec![("127.0.0.1".to_string(), 6000, "tcp4")]);
        assert_eq!(listeners.len(), 3);
    }

    #[test]
    fn process_info_batches_by_ancestry_level_and_stops_at_max_depth() {
        let mut batches: Vec<Vec<u32>> = Vec::new();
        let info = read_process_info_with_ancestors_with(&[100], |pending| {
            batches.push(pending.to_vec());
            let mut batch = HashMap::new();
            for pid in pending {
                let (ppid, command) = match *pid {
                    100 => (200, "node server.js"),
                    200 => (300, "node vite"),
                    300 => (400, "sh -c npm run dev"),
                    400 => (500, "npm run dev"),
                    _ => (1, "root"),
                };
                batch.insert(*pid, (Some(ppid), command.to_string()));
            }
            batch
        });
        assert_eq!(
            batches,
            vec![vec![100], vec![200], vec![300], vec![400]],
            "one batch per lineage level, bounded by PROCESS_LINEAGE_MAX_DEPTH"
        );
        assert!(info.contains_key(&100));
        assert!(info.contains_key(&400));
        assert!(
            !info.contains_key(&500),
            "the ancestor beyond max depth is never probed"
        );
    }

    #[test]
    fn cwd_batch_covers_listener_pids_and_all_ancestor_pids() {
        let mut info = HashMap::new();
        info.insert(456u32, (Some(789), "node vite".to_string()));
        info.insert(789u32, (Some(1), "sh -c vite".to_string()));

        let mut batches: Vec<Vec<u32>> = Vec::new();
        let cwds = read_process_cwd_with_lineage_with(&[123, 456], &info, |pids| {
            batches.push(pids.to_vec());
            let mut result = HashMap::new();
            result.insert(789u32, "/repo/app".to_string());
            result
        });

        assert_eq!(
            batches,
            vec![vec![123, 456, 789]],
            "one cwd batch covers listener pids plus every lineage ancestor, deduped and sorted"
        );
        assert_eq!(cwds.get(&789), Some(&"/repo/app".to_string()));
    }

    #[test]
    fn classified_rows_sort_by_first_port_then_pid() {
        let mut listener_map = BTreeMap::new();
        listener_map.insert(
            300,
            listener_proc("node", &[("127.0.0.1", 5173, "tcp4")]),
        );
        listener_map.insert(
            100,
            listener_proc("node", &[("127.0.0.1", 5173, "tcp4")]),
        );
        listener_map.insert(
            200,
            listener_proc("node", &[("127.0.0.1", 3000, "tcp4")]),
        );
        let info = parse_process_info(
            "300 1 node /repo/node_modules/.bin/vite\n\
             100 1 node /repo/node_modules/.bin/vite\n\
             200 1 node /repo/node_modules/.bin/vite\n",
        );
        let table = ProcTable {
            info,
            cwds: HashMap::new(),
        };

        let rows = build_local_server_rows_with(999, listener_map, &table, |_| true);
        let order: Vec<(u32, u32)> = rows
            .iter()
            .map(|row| (row.ports[0], row.pid))
            .collect();
        assert_eq!(order, vec![(3000, 200), (5173, 100), (5173, 300)]);
    }

    #[test]
    fn lineage_and_cwd_resolution_use_batched_tables() {
        let info = parse_process_info(
            "123 456 node generic-listener.js\n456 789 node /repo/node_modules/.bin/vite\n789 1 sh -c fallback\n",
        );
        let cwds = parse_lsof_cwd_output("p123\nn\np789\nn/repo/app\n");
        let table = ProcTable { info, cwds };
        assert_eq!(
            table.lineage_command_lines(123).as_deref(),
            Some("node generic-listener.js node /repo/node_modules/.bin/vite sh -c fallback")
        );
        assert_eq!(table.info(123).0, Some(456));
        assert_eq!(table.cwd_with_lineage(123).as_deref(), Some("/repo/app"));
        assert_eq!(table.cwd_with_lineage(999), None);
        assert_eq!(table.lineage_command_lines(999), None);
    }

    #[test]
    fn unstoppable_server_entry_has_false_flag_and_exact_reason() {
        let mut entry = json!({ "pid": 321 });
        apply_stoppability_fields(&mut entry, false);
        assert_eq!(entry["isStoppable"], json!(false));
        assert_eq!(
            entry["stopDisabledReason"],
            json!("Synara cannot signal this process.")
        );

        let mut stoppable = json!({ "pid": 321 });
        apply_stoppability_fields(&mut stoppable, true);
        assert_eq!(stoppable["isStoppable"], json!(true));
        assert!(
            stoppable.get("stopDisabledReason").is_none(),
            "stoppable rows must not include stopDisabledReason"
        );
    }

    #[test]
    fn stop_messages_match_upstream_exact_strings() {
        assert_eq!(STOP_STALE_MESSAGE, "That local server is no longer running.");
        assert_eq!(
            unstoppable_stop_message(Some("Synara cannot signal this process.")),
            "Synara cannot signal this process."
        );
        assert_eq!(
            unstoppable_stop_message(None),
            "Synara cannot stop this process."
        );
        assert_eq!(unstoppable_stop_message(Some("   ")), "Synara cannot stop this process.");
        assert_eq!(STOP_SIGNAL_SETTLE_MS, 450);
        assert_eq!(settle_message(true), "Stop signal sent; the process is still shutting down.");
        assert_eq!(settle_message(false), "Stopped.");
        assert_eq!(STOP_SIGNAL_SENT_MESSAGE, settle_message(true));
        assert_eq!(STOP_STOPPED_MESSAGE, settle_message(false));
        assert_eq!(
            signal_failure_message("kill: (123) - No such process"),
            "kill: (123) - No such process"
        );
        assert_eq!(
            signal_failure_message("  "),
            "Failed to stop the local server."
        );
    }

    #[test]
    fn stale_stop_target_reports_exact_message_without_signaling() {
        let result = stop_local_server(&json!({ "pid": u32::MAX, "port": 1 }))
            .expect("stale stop result");
        assert_eq!(result["pid"], json!(u32::MAX));
        assert_eq!(result["stopped"], json!(false));
        assert_eq!(result["message"], json!("That local server is no longer running."));
    }

    fn listener_proc(command: &str, addresses: &[(&str, u32, &'static str)]) -> Proc {
        Proc {
            command: command.to_string(),
            addresses: addresses
                .iter()
                .map(|(host, port, family)| (host.to_string(), *port, *family))
                .collect(),
        }
    }

    fn row_factory(pid: u32, port: u32) -> LocalServerRow {
        LocalServerRow {
            id: format!("{pid}:{port}"),
            pid,
            ppid: Some(pid.saturating_sub(1)),
            command: "node".to_string(),
            display_name: "Vite",
            public_args: "node /repo/node_modules/.bin/vite".to_string(),
            ports: vec![port],
            addresses: vec![json!({
                "host": "127.0.0.1",
                "port": port,
                "family": "tcp4",
                "url": format!("http://127.0.0.1:{port}"),
            })],
            candidate_urls: vec![format!("http://127.0.0.1:{port}")],
            detection_args: "node /repo/node_modules/.bin/vite".to_string(),
            cwd: Some("/repo/app".to_string()),
            is_stoppable: true,
        }
    }

    #[test]
    fn classified_rows_are_stoppable_and_excluded_raw_listeners_are_not() {
        let mut listener_map = BTreeMap::new();
        listener_map.insert(
            100,
            listener_proc("node", &[("127.0.0.1", 5173, "tcp4")]),
        );
        listener_map.insert(
            200,
            listener_proc("postgres", &[("127.0.0.1", 5432, "tcp4")]),
        );
        listener_map.insert(
            300,
            listener_proc("node", &[("127.0.0.1", 3000, "tcp4")]),
        );
        let info = parse_process_info(
            "100 1 node /repo/node_modules/.bin/vite\n\
             200 1 postgres -D /data\n\
             300 1 node server.js\n",
        );
        let table = ProcTable {
            info,
            cwds: HashMap::new(),
        };

        let rows = build_local_server_rows_with(999, listener_map.clone(), &table, |_| true);
        assert_eq!(rows.len(), 1, "only the classified dev server is a row");
        assert_eq!(rows[0].pid, 100);
        assert_eq!(rows[0].ports, vec![5173]);
        assert!(rows[0].is_stoppable);
        assert_eq!(rows[0].display_name, "Vite");

        // The classified row is a stoppable stop target.
        let target = find_local_server_row(&rows, 100, 5173).expect("classified target");
        assert!(target.is_stoppable);

        // Raw listeners excluded by classification are not stop targets even
        // though they own the advertised port.
        assert!(
            find_local_server_row(&rows, 200, 5432).is_none(),
            "ignored postgres listener must not be stoppable"
        );
        assert!(
            find_local_server_row(&rows, 300, 3000).is_none(),
            "generic non-dev node listener must not be stoppable"
        );

        let unstoppable = build_local_server_rows_with(999, listener_map, &table, |_| false);
        assert!(!unstoppable[0].is_stoppable, "signalability flows from the row");
    }

    #[test]
    fn stale_and_excluded_targets_report_exact_stale_message_without_signaling() {
        let signaled = Cell::new(false);
        let reconciled = Cell::new(false);

        // `None` models both a stale row and a raw listener excluded by
        // classification (find_local_server_row returns None for both).
        let result = stop_local_server_target_with(
            4242,
            None,
            |_| {
                signaled.set(true);
                Ok(())
            },
            |_, _, _| reconciled.set(true),
            || panic!("settle must not run for a stale target"),
            |_| panic!("alive probe must not run for a stale target"),
        );

        assert!(!signaled.get(), "excluded/stale target must not be signaled");
        assert!(!reconciled.get());
        assert_eq!(result["pid"], json!(4242));
        assert_eq!(result["stopped"], json!(false));
        assert_eq!(result["message"], json!(STOP_STALE_MESSAGE));
    }

    #[test]
    fn unstoppable_row_reports_disabled_message_without_signaling() {
        let mut row = row_factory(700, 5173);
        row.is_stoppable = false;
        let result = stop_local_server_target_with(
            700,
            Some(&row),
            |_| panic!("unstoppable target must not be signaled"),
            |_, _, _| panic!("unstoppable target must not reconcile a tracked run"),
            || panic!("settle must not run"),
            |_| panic!("alive probe must not run"),
        );
        assert_eq!(result["stopped"], json!(false));
        assert_eq!(
            result["message"],
            json!("Synara cannot signal this process.")
        );
    }

    #[test]
    fn tracked_reconciliation_reuses_the_classified_row_target() {
        // A generic child listener that inherits a dev-tool parent's lineage and
        // cwd: the builder resolves ppid/cwd from lineage, and stop must hand
        // that same classified target to tracked-run reconciliation rather than
        // recomputing it.
        let mut listener_map = BTreeMap::new();
        listener_map.insert(
            100,
            listener_proc("node", &[("127.0.0.1", 5173, "tcp4")]),
        );
        let info = parse_process_info(
            "100 456 node generic-listener.js\n\
             456 1 node /repo/node_modules/.bin/vite\n",
        );
        let cwds = parse_lsof_cwd_output("p456\nn/repo/app\n");
        let table = ProcTable { info, cwds };
        let rows = build_local_server_rows_with(999, listener_map, &table, |_| true);
        assert_eq!(rows.len(), 1);
        let target = find_local_server_row(&rows, 100, 5173).expect("classified target");
        assert_eq!(target.ppid, Some(456));
        assert_eq!(target.cwd.as_deref(), Some("/repo/app"));

        let signaled = Cell::new(false);
        let reconciled: std::cell::RefCell<Option<(u32, Option<u32>, Option<String>)>> =
            std::cell::RefCell::new(None);
        let settled = Cell::new(false);
        let result = stop_local_server_target_with(
            100,
            Some(target),
            |pid| {
                signaled.set(pid == 100);
                Ok(())
            },
            |pid, ppid, cwd| {
                *reconciled.borrow_mut() = Some((pid, ppid, cwd.map(str::to_string)));
            },
            || settled.set(true),
            |_| false,
        );

        assert!(signaled.get());
        assert!(settled.get());
        assert_eq!(
            reconciled.borrow().clone(),
            Some((100, Some(456), Some("/repo/app".to_string()))),
            "reconciliation must use the classified row's ppid/cwd"
        );
        assert_eq!(result["stopped"], json!(true));
        assert_eq!(result["message"], json!(STOP_STOPPED_MESSAGE));
    }

    #[test]
    fn stop_target_reports_signal_failure_and_keeps_settle_messages() {
        let row = row_factory(800, 5173);
        let reconciled = Cell::new(false);
        let result = stop_local_server_target_with(
            800,
            Some(&row),
            |_| Err("kill: (800) - No such process".to_string()),
            |_, _, _| reconciled.set(true),
            || panic!("settle must not run after signal failure"),
            |_| panic!("alive probe must not run after signal failure"),
        );
        assert!(reconciled.get(), "reconciliation still runs like upstream");
        assert_eq!(result["stopped"], json!(false));
        assert_eq!(result["message"], json!("kill: (800) - No such process"));

        let alive = stop_local_server_target_with(
            800,
            Some(&row),
            |_| Ok(()),
            |_, _, _| {},
            || {},
            |_| true,
        );
        assert_eq!(alive["stopped"], json!(false));
        assert_eq!(alive["message"], json!(STOP_SIGNAL_SENT_MESSAGE));
    }

    #[test]
    fn address_host_compare_matches_upstream_locale_order() {
        let mut hosts = vec![
            "127.0.0.1",
            "localhost",
            "*",
            "::1",
            "0.0.0.0",
            "::",
            "10.0.0.1",
            "Ahost",
            "ahost",
        ];
        hosts.sort_by(|left, right| localeish_host_compare(left, right));
        assert_eq!(
            hosts,
            vec![
                "::",
                "::1",
                "*",
                "0.0.0.0",
                "10.0.0.1",
                "127.0.0.1",
                "ahost",
                "Ahost",
                "localhost",
            ],
            "matches ICU root/en-US localeCompare ordering for lsof hosts"
        );
    }

    #[test]
    fn addresses_dedupe_then_sort_by_port_and_host_without_family_tie_break() {
        let mut listener_map = BTreeMap::new();
        listener_map.insert(
            100,
            listener_proc(
                "node",
                &[
                    ("127.0.0.1", 5173, "tcp4"),
                    ("*", 5173, "tcp4"),
                    ("::1", 5173, "tcp6"),
                    ("*", 5173, "tcp"),
                    ("127.0.0.1", 5173, "tcp4"),
                    ("*", 5173, "tcp4"),
                    ("127.0.0.1", 3000, "tcp4"),
                ],
            ),
        );
        let info = parse_process_info("100 1 node /repo/node_modules/.bin/vite\n");
        let table = ProcTable {
            info,
            cwds: HashMap::new(),
        };
        let rows = build_local_server_rows_with(999, listener_map, &table, |_| true);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.ports, vec![3000, 5173]);
        let addresses: Vec<(&str, u64, &str)> = row
            .addresses
            .iter()
            .map(|address| {
                (
                    address["host"].as_str().expect("host"),
                    address["port"].as_u64().expect("port"),
                    address["family"].as_str().expect("family"),
                )
            })
            .collect();
        assert_eq!(
            addresses,
            vec![
                ("127.0.0.1", 3000, "tcp4"),
                ("::1", 5173, "tcp6"),
                ("*", 5173, "tcp4"),
                ("*", 5173, "tcp"),
                ("127.0.0.1", 5173, "tcp4"),
            ],
            "dedupe by family:host:port, sort by port then locale host, and preserve listener order for host ties"
        );
        assert_eq!(
            row.candidate_urls,
            vec![
                "http://127.0.0.1:3000".to_string(),
                "http://[::1]:5173".to_string(),
                "http://localhost:5173".to_string(),
            ],
            "page-title probe order follows the sorted addresses and caps at three"
        );
    }

    #[test]
    fn empty_page_title_candidates_and_results_are_treated_as_unresolved() {
        let urls = candidate_page_title_urls([
            Some(String::new()),
            Some("http://localhost:59421/".to_string()),
            None,
            Some(String::new()),
            Some("http://localhost:59422/".to_string()),
        ]);
        assert_eq!(
            urls,
            vec![
                "http://localhost:59421/".to_string(),
                "http://localhost:59422/".to_string(),
            ]
        );

        let mut seen = Vec::new();
        let title = first_resolved_page_title(&urls, |url| {
            seen.push(url.to_string());
            match url {
                "http://localhost:59421/" => Some(String::new()),
                _ => Some("Resolved".to_string()),
            }
        });
        assert_eq!(title, Some("Resolved".to_string()));
        assert_eq!(seen.len(), 2);
    }

    #[test]
    fn page_title_enrichment_applies_first_resolved_title_to_its_server_index() {
        let mut servers = vec![
            json!({ "id": "1:3000" }),
            json!({ "id": "2:5173" }),
            json!({ "id": "3:8080" }),
        ];
        let targets = vec![
            PageTitleProbeTarget {
                server_index: 2,
                urls: vec!["http://127.0.0.1:59432/".to_string()],
            },
            PageTitleProbeTarget {
                server_index: 0,
                urls: vec![
                    "http://127.0.0.1:59431/first".to_string(),
                    "http://127.0.0.1:59431/second".to_string(),
                ],
            },
        ];
        let fetch = |url: &str| -> Option<String> {
            match url {
                "http://127.0.0.1:59431/first" => None,
                "http://127.0.0.1:59431/second" => Some("Second".to_string()),
                "http://127.0.0.1:59432/" => Some("Third".to_string()),
                _ => None,
            }
        };
        enrich_page_titles_with(&mut servers, &targets, &fetch);
        assert_eq!(servers[0]["pageTitle"], json!("Second"));
        assert!(servers[1].get("pageTitle").is_none());
        assert_eq!(servers[2]["pageTitle"], json!("Third"));
    }

    #[test]
    fn page_title_cache_uses_failure_ttl_for_empty_titles() {
        let mut cache = PageTitleCache::new();
        cache.store("http://localhost:1/empty", Some(String::new()), 1_000);
        assert_eq!(
            cache.get("http://localhost:1/empty", 1_000 + 9_999),
            Some(Some(String::new()))
        );
        assert_eq!(cache.get("http://localhost:1/empty", 1_000 + 10_000), None);
    }

    #[test]
    fn page_title_candidates_skip_empty_entries_before_capping() {
        let urls = candidate_page_title_urls([
            None,
            Some(String::new()),
            Some("http://localhost:1/".to_string()),
            Some("http://localhost:1/".to_string()),
            Some("http://localhost:2/".to_string()),
            Some("http://localhost:3/".to_string()),
            Some("http://localhost:4/".to_string()),
        ]);
        assert_eq!(
            urls,
            vec![
                "http://localhost:1/".to_string(),
                "http://localhost:2/".to_string(),
                "http://localhost:3/".to_string(),
            ]
        );
    }

    #[test]
    fn page_title_probe_targets_skip_non_probeable_and_url_less_rows() {
        let mut metro = row_factory(200, 8081);
        metro.display_name = "Metro";
        metro.detection_args = "node ./node_modules/metro/src/index.js".to_string();
        let mut expo_plain = row_factory(300, 8082);
        expo_plain.display_name = "Expo";
        expo_plain.detection_args =
            "node ./node_modules/@expo/cli/build/bin/cli start".to_string();
        let mut expo_web = row_factory(400, 8083);
        expo_web.display_name = "Expo";
        expo_web.detection_args =
            "node ./node_modules/@expo/cli/build/bin/cli start --web".to_string();
        let mut no_urls = row_factory(500, 5174);
        no_urls.candidate_urls.clear();

        let rows = vec![
            row_factory(100, 5173),
            metro,
            expo_plain,
            expo_web,
            no_urls,
        ];
        let targets = page_title_probe_targets(&rows);
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].server_index, 0);
        assert_eq!(targets[0].urls, rows[0].candidate_urls);
        assert_eq!(targets[1].server_index, 3);
        assert_eq!(targets[1].urls, rows[3].candidate_urls);
    }

    #[test]
    fn page_title_enrichment_preserves_server_indices_when_results_finish_out_of_order() {
        let mut servers = vec![
            json!({ "id": "0:3000" }),
            json!({ "id": "1:3001" }),
            json!({ "id": "2:3002" }),
        ];
        let targets = vec![
            PageTitleProbeTarget {
                server_index: 2,
                urls: vec!["http://127.0.0.1:59701/slow".to_string()],
            },
            PageTitleProbeTarget {
                server_index: 0,
                urls: vec!["http://127.0.0.1:59701/fast".to_string()],
            },
        ];
        let fetch = |url: &str| -> Option<String> {
            match url {
                "http://127.0.0.1:59701/slow" => {
                    thread::sleep(Duration::from_millis(80));
                    Some("Slow Result".to_string())
                }
                "http://127.0.0.1:59701/fast" => Some("Fast Result".to_string()),
                _ => None,
            }
        };
        enrich_page_titles_with(&mut servers, &targets, &fetch);
        assert_eq!(servers[2]["pageTitle"], json!("Slow Result"));
        assert_eq!(servers[0]["pageTitle"], json!("Fast Result"));
        assert!(servers[1].get("pageTitle").is_none());
    }

    #[test]
    fn page_title_enrichment_isolates_failed_urls_and_falls_back_to_next_candidate() {
        let mut servers = vec![
            json!({ "id": "0:3000" }),
            json!({ "id": "1:3001" }),
        ];
        let targets = vec![
            PageTitleProbeTarget {
                server_index: 0,
                urls: vec![
                    "http://127.0.0.1:59702/fail".to_string(),
                    "http://127.0.0.1:59702/recover".to_string(),
                ],
            },
            PageTitleProbeTarget {
                server_index: 1,
                urls: vec!["http://127.0.0.1:59702/other".to_string()],
            },
        ];
        let fetch = |url: &str| -> Option<String> {
            match url {
                "http://127.0.0.1:59702/fail" => None,
                "http://127.0.0.1:59702/recover" => Some("Recovered".to_string()),
                "http://127.0.0.1:59702/other" => Some("Other".to_string()),
                _ => None,
            }
        };
        enrich_page_titles_with(&mut servers, &targets, &fetch);
        assert_eq!(servers[0]["pageTitle"], json!("Recovered"));
        assert_eq!(servers[1]["pageTitle"], json!("Other"));
    }

    #[test]
    fn page_title_enrichment_ignores_empty_titles() {
        let mut servers = vec![
            json!({ "id": "0:3000" }),
            json!({ "id": "1:3001" }),
            json!({ "id": "2:3002" }),
        ];
        let targets = vec![
            PageTitleProbeTarget {
                server_index: 0,
                urls: vec!["http://127.0.0.1:59703/empty".to_string()],
            },
            PageTitleProbeTarget {
                server_index: 1,
                urls: vec![
                    "http://127.0.0.1:59703/first-empty".to_string(),
                    "http://127.0.0.1:59703/second".to_string(),
                ],
            },
            PageTitleProbeTarget {
                server_index: 2,
                urls: vec!["http://127.0.0.1:59703/title".to_string()],
            },
        ];
        let fetch = |url: &str| -> Option<String> {
            match url {
                "http://127.0.0.1:59703/empty" => Some(String::new()),
                "http://127.0.0.1:59703/first-empty" => Some(String::new()),
                "http://127.0.0.1:59703/second" => Some("Second".to_string()),
                "http://127.0.0.1:59703/title" => Some("Title".to_string()),
                _ => None,
            }
        };
        enrich_page_titles_with(&mut servers, &targets, &fetch);
        assert!(servers[0].get("pageTitle").is_none());
        assert_eq!(servers[1]["pageTitle"], json!("Second"));
        assert_eq!(servers[2]["pageTitle"], json!("Title"));
    }

    #[test]
    fn page_title_enrichment_follows_local_redirect_and_rejects_external_redirect() {
        let server = TestServer::start(|path| match path {
            "/" => TestResponse::new(302, "").header("Location", "/app"),
            "/app" => TestResponse::new(200, "<title>Local Redirect</title>")
                .header("Content-Type", "text/html"),
            "/external" => TestResponse::new(302, "").header("Location", "https://example.com/"),
            _ => TestResponse::new(404, ""),
        });
        let mut servers = vec![json!({ "id": "0:3000" }), json!({ "id": "1:3001" })];
        let targets = vec![
            PageTitleProbeTarget {
                server_index: 1,
                urls: vec![server.url().to_string()],
            },
            PageTitleProbeTarget {
                server_index: 0,
                urls: vec![format!("{}/external", server.url())],
            },
        ];
        let fetch: &(dyn Fn(&str) -> Option<String> + Sync) = &fetch_page_title_from_url;
        enrich_page_titles_with(&mut servers, &targets, fetch);
        assert_eq!(servers[1]["pageTitle"], json!("Local Redirect"));
        assert!(servers[0].get("pageTitle").is_none());
        assert_eq!(server.hits(), 3);
    }

    #[test]
    fn page_title_fetch_times_out_slow_probe_without_blocking_other_probes() {
        assert_eq!(PAGE_TITLE_FETCH_TIMEOUT_MS, 650);
        let slow = TestServer::start(|_| {
            TestResponse::new(200, "<title>Too Slow</title>")
                .header("Content-Type", "text/html")
                .delay(1_500)
        });
        let fast = TestServer::start(|_| {
            TestResponse::new(200, "<title>Fast</title>").header("Content-Type", "text/html")
        });
        assert_eq!(
            fetch_page_title_from_url_inner_with_timeout(slow.url(), Duration::from_millis(150)),
            None
        );
        assert_eq!(
            fetch_page_title_from_url_inner_with_timeout(
                fast.url(),
                Duration::from_secs(5)
            ),
            Some("Fast".to_string())
        );
    }

    #[test]
    fn page_title_redirect_hops_get_a_fresh_timeout_budget() {
        let server = TestServer::start(|path| match path {
            "/a" => TestResponse::new(302, "")
                .header("Location", "/b")
                .delay(800),
            "/b" => TestResponse::new(302, "")
                .header("Location", "/c")
                .delay(800),
            "/c" => TestResponse::new(200, "<title>Hop</title>")
                .header("Content-Type", "text/html")
                .delay(800),
            _ => TestResponse::new(404, ""),
        });
        assert_eq!(
            fetch_page_title_from_url_inner_with_timeout(
                &format!("{}/a", server.url()),
                Duration::from_millis(2_000)
            ),
            Some("Hop".to_string()),
            "each redirect hop resets the per-fetch timeout like upstream AbortSignal.timeout"
        );
        assert_eq!(server.hits(), 3);
    }
}
