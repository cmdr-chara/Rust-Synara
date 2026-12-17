//! `server.listLocalServers` / `server.stopLocalServer` — enumerate TCP
//! listeners on this machine so the UI can attribute and stop stray dev
//! servers. Backed by `lsof`/`ps` (no procfs assumptions).

use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::process::Command;
use std::sync::LazyLock;

use crate::process_argument_redaction::redact_process_table_args;
use crate::todo::WsErr;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("LOCAL_SERVERS"))
}

struct Proc {
    command: String,
    addresses: Vec<(String, u32, &'static str)>,
}

/// `lsof -nP -iTCP -sTCP:LISTEN -F pcn` → per-pid command + listen addresses.
fn listeners() -> BTreeMap<u32, Proc> {
    let mut map: BTreeMap<u32, Proc> = BTreeMap::new();
    let Ok(out) = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"])
        .output()
    else {
        return map;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut pid: u32 = 0;
    let mut command = String::new();
    for line in text.lines() {
        let (tag, val) = line.split_at(line.len().min(1));
        match tag {
            "p" => {
                pid = val.trim_start_matches('p').parse().unwrap_or(0);
            }
            "c" => command = val.to_string(),
            "n" if pid > 1 => {
                let name = val;
                // "*:8080", "127.0.0.1:8080", "[::1]:8080"
                let Some((host, port_s)) = name.rsplit_once(':') else {
                    continue;
                };
                let Ok(port) = port_s.parse::<u32>() else {
                    continue;
                };
                let family = if host.contains(':') || host.contains(']') {
                    "tcp6"
                } else {
                    "tcp4"
                };
                map.entry(pid)
                    .or_insert_with(|| Proc {
                        command: command.clone(),
                        addresses: Vec::new(),
                    })
                    .addresses
                    .push((host.trim_matches(['[', ']']).to_string(), port, family));
            }
            _ => {}
        }
    }
    map
}

fn ps_field(pid: u32, field: &str) -> Option<String> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", &format!("{field}=")])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn proc_cwd(pid: u32) -> Option<String> {
    let out = Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|l| l.starts_with('n'))
        .map(|l| l[1..].to_string())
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

/// Process-lineage-aware lookups for `ps`/`lsof` results. Cache per poll so a
/// deep chain is not re-queried once per listener row.
#[derive(Default)]
struct ProcTable {
    info: HashMap<u32, (Option<u32>, String)>,
    cwds: HashMap<u32, Option<String>>,
}

impl ProcTable {
    fn info(&mut self, pid: u32) -> (Option<u32>, String) {
        if let Some((ppid, args)) = self.info.get(&pid) {
            return (*ppid, args.clone());
        }
        let ppid = ps_field(pid, "ppid").and_then(|s| s.parse::<u32>().ok());
        let args = ps_field(pid, "args").unwrap_or_default();
        self.info.insert(pid, (ppid, args.clone()));
        (ppid, args)
    }

    fn cwd(&mut self, pid: u32) -> Option<String> {
        if let Some(cwd) = self.cwds.get(&pid) {
            return cwd.clone();
        }
        let cwd = proc_cwd(pid).filter(|cwd| !cwd.trim().is_empty());
        self.cwds.insert(pid, cwd.clone());
        cwd
    }

    /// Command lines from the listener up its ancestry, so a generic port-holder
    /// can still be classified by the dev tool that spawned it.
    fn lineage_command_lines(&mut self, pid: u32) -> Option<String> {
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
    fn cwd_with_lineage(&mut self, pid: u32) -> Option<String> {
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

pub fn list_local_servers() -> Result<Value, WsErr> {
    // Upstream reads listeners only through `lsof`/`ps`, which do not exist on
    // Windows; the monitor is inert there rather than guessing from netstat.
    if cfg!(windows) {
        return Ok(json!({ "generatedAt": iso_now(), "servers": [] }));
    }
    let self_pid = std::process::id();
    let mut table = ProcTable::default();
    let mut servers = Vec::new();
    for (pid, proc_) in listeners() {
        if pid == self_pid || proc_.addresses.is_empty() {
            continue;
        }
        let mut raw_addresses = proc_.addresses.clone();
        raw_addresses.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then_with(|| left.0.cmp(&right.0))
                .then_with(|| left.2.cmp(right.2))
        });
        let mut seen = std::collections::HashSet::new();
        raw_addresses.retain(|(host, port, family)| {
            seen.insert((*family, host.clone(), *port))
        });
        let mut ports: Vec<u32> = raw_addresses.iter().map(|a| a.1).collect();
        ports.sort_unstable();
        ports.dedup();
        let addresses: Vec<Value> = raw_addresses
            .iter()
            .map(|(host, port, family)| {
                json!({
                    "host": host,
                    "port": port,
                    "family": family,
                    "url": address_url(host, *port),
                })
            })
            .collect();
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
        let mut entry = json!({
            "id": id,
            "pid": pid,
            "command": proc_.command,
            "displayName": display_name,
            "args": public_args,
            "ports": ports,
            "addresses": addresses,
            "isStoppable": true,
        });
        if let Some(ppid) = ppid {
            entry["ppid"] = json!(ppid);
        }
        if let Some(cwd) = cwd {
            entry["cwd"] = json!(cwd);
        }
        servers.push(entry);
    }
    Ok(json!({ "generatedAt": iso_now(), "servers": servers }))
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
        return Ok(json!({
            "pid": pid,
            "stopped": false,
            "message": "cannot stop the serving process",
        }));
    }
    // No listener can be attributed on Windows because the monitor is inert
    // there; refuse without probing for a Unix-only `lsof`.
    if cfg!(windows) {
        return Ok(json!({
            "pid": pid,
            "stopped": false,
            "message": "process is not listening on that port",
        }));
    }
    // Only kill when the pid actually owns the advertised port.
    let listeners_map = listeners();
    let Some(target) = listeners_map.get(&pid) else {
        return Ok(json!({
            "pid": pid,
            "stopped": false,
            "message": "process is not listening on that port",
        }));
    };
    if !target.addresses.iter().any(|a| a.1 == port) {
        return Ok(json!({
            "pid": pid,
            "stopped": false,
            "message": "process is not listening on that port",
        }));
    }
    // Capture the listener identity before signaling. Upstream
    // `stopLocalServerAndTrackedProjectRun` reconciles a tracked project dev
    // server after the port owner is stopped, matching it by pid lineage or cwd
    // containment (`localServerMatchesRun`). Resolve cwd across the lineage so a
    // generic port-holding child still matches its dev-tool parent's directory.
    // On Windows no listener is detected here, so this path never signals
    // arbitrary processes.
    let mut table = ProcTable::default();
    let ppid = table.info(pid).0;
    let cwd = table.cwd_with_lineage(pid);
    let status = Command::new("/bin/kill")
        .arg(pid.to_string())
        .status()
        .map_err(|e| err(format!("kill failed: {e}")))?;
    let stopped = status.success();
    crate::projects_devserver::stop_tracked_dev_server_for_local_server(pid, ppid, cwd.as_deref());
    Ok(json!({ "pid": pid, "stopped": stopped }))
}

#[cfg(test)]
mod tests {
    use super::{
        address_url, detect_dev_server_kind_from_text, is_ignored_local_server_process,
        normalize_command_name, public_local_server_args, tokenize_command_line,
    };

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
}
