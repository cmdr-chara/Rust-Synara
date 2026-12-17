//! `provider.listSkillsCatalog`, `provider.listSkills` and
//! `provider.getComposerCapabilities` — filesystem skill discovery over the
//! same roots the server scans (`~/.synara/skills`-equivalent plus every
//! provider-native skills folder), without needing provider CLIs.

use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::todo::WsErr;

pub(crate) fn handles(tag: &str) -> bool {
    matches!(
        tag,
        "provider.listSkillsCatalog"
            | "provider.listSkills"
            | "provider.getComposerCapabilities"
            | "provider.listPlugins"
            | "provider.readPlugin"
    )
}

pub(crate) fn handle(tag: &str, payload: &Value) -> Result<Value, WsErr> {
    match tag {
        "provider.listSkillsCatalog" => list_skills_catalog(payload),
        "provider.listSkills" => list_skills(payload),
        "provider.getComposerCapabilities" => composer_capabilities(payload),
        "provider.listPlugins" => list_plugins(payload),
        "provider.readPlugin" => read_plugin(payload),
        _ => Err(err(format!("unhandled native tag {tag}"))),
    }
}

fn err(message: impl Into<String>) -> WsErr {
    WsErr(message.into(), None)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn base_dir() -> PathBuf {
    // state_dir() is `<base>/userdata`.
    PathBuf::from(crate::todo::state_dir())
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(crate::todo::state_dir()))
}

fn synara_skills_dir() -> PathBuf {
    base_dir().join("skills")
}

fn canon(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok()
}

// ── Frontmatter parsing ──────────────────────────────────────────────

fn strip_quotes(value: &str) -> String {
    let t = value.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1].trim().to_string()
    } else {
        t.to_string()
    }
}

fn parse_scalar(value: &str) -> Value {
    let unquoted = strip_quotes(value);
    match unquoted.to_lowercase().as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::String(unquoted),
    }
}

fn extract_frontmatter_block(markdown: &str) -> Option<String> {
    let normalized = markdown.replace("\r\n", "\n");
    if !normalized.starts_with("---") {
        return None;
    }
    let open_end = normalized.find('\n')?;
    if !normalized[3..open_end]
        .chars()
        .all(|ch| ch == ' ' || ch == '\t')
    {
        return None;
    }
    let body_start = open_end + 1;
    let mut line_start = body_start;
    while line_start <= normalized.len() {
        let line_end = normalized[line_start..]
            .find('\n')
            .map(|index| line_start + index)
            .unwrap_or(normalized.len());
        let line = &normalized[line_start..line_end];
        if let Some(rest) = line.strip_prefix("---") {
            if rest.chars().all(|ch| ch == ' ' || ch == '\t') {
                let block = &normalized[body_start..line_start];
                return Some(block.strip_suffix('\n').unwrap_or(block).to_string());
            }
        }
        if line_end == normalized.len() {
            break;
        }
        line_start = line_end + 1;
    }
    None
}

fn fold_block_scalar(lines: &[&str]) -> String {
    let mut out = String::new();
    let mut pending_blank = 0usize;
    let mut previous_indented = false;
    let mut has_content = false;
    for line in lines {
        if line.trim().is_empty() {
            pending_blank += 1;
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if has_content {
            if pending_blank > 0 {
                for _ in 0..pending_blank {
                    out.push('\n');
                }
            } else if indented || previous_indented {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        out.push_str(line);
        has_content = true;
        pending_blank = 0;
        previous_indented = indented;
    }
    out
}

fn parse_frontmatter_block(block: &str) -> Vec<(String, Value)> {
    let lines: Vec<&str> = block.split('\n').collect();
    let mut out: Vec<(String, Value)> = Vec::new();
    let mut metadata_short: Option<String> = None;
    let mut in_metadata = false;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            in_metadata = false;
        }
        let Some(colon) = line.find(':') else {
            index += 1;
            continue;
        };
        let key = line[..colon].trim().to_string();
        let raw_value = line[colon + 1..].trim();
        if key.is_empty() {
            index += 1;
            continue;
        }
        if !indented && raw_value.is_empty() && key == "metadata" {
            in_metadata = true;
            index += 1;
            continue;
        }
        if in_metadata && indented {
            if key == "short-description" && !raw_value.is_empty() {
                metadata_short = Some(strip_quotes(raw_value));
            }
            index += 1;
            continue;
        }
        if indented {
            index += 1;
            continue;
        }
        if matches!(raw_value, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
            let folded = raw_value.starts_with('>');
            let mut block_lines: Vec<&str> = Vec::new();
            let mut next = index + 1;
            while next < lines.len() {
                let candidate = lines[next];
                if candidate.trim().is_empty()
                    || candidate.starts_with(' ')
                    || candidate.starts_with('\t')
                {
                    block_lines.push(candidate);
                    next += 1;
                } else {
                    break;
                }
            }
            let base_indent = block_lines
                .iter()
                .find(|line| !line.trim().is_empty())
                .map(|line| {
                    line.chars()
                        .take_while(|ch| *ch == ' ' || *ch == '\t')
                        .count()
                })
                .unwrap_or(0);
            let stripped: Vec<&str> = block_lines
                .iter()
                .map(|line| {
                    if line.trim().is_empty() {
                        ""
                    } else {
                        let mut count = 0;
                        let mut byte_index = 0;
                        for (offset, ch) in line.char_indices() {
                            if count >= base_indent || (ch != ' ' && ch != '\t') {
                                byte_index = offset;
                                break;
                            }
                            count += 1;
                            byte_index = offset + ch.len_utf8();
                        }
                        &line[byte_index..]
                    }
                })
                .collect();
            let content = if folded {
                fold_block_scalar(&stripped)
            } else {
                stripped.join("\n")
            };
            out.push((key, Value::String(content.trim().to_string())));
            index = next;
            continue;
        }
        if raw_value.is_empty() {
            index += 1;
            continue;
        }
        out.push((key, parse_scalar(raw_value)));
        index += 1;
    }
    if let Some(short) = metadata_short {
        if !out.iter().any(|(k, _)| k == "short-description") {
            out.push(("short-description".to_string(), Value::String(short)));
        }
    }
    out
}

/// Minimal YAML-subset frontmatter reader: `key: value` lines, `key: >`/`>-`
/// folded blocks, and one nested map level (for `metadata.short-description`).
/// Falls back to the lenient line reader on anything else — matching the
/// server's parse-then-fallback contract.
fn parse_frontmatter(markdown: &str) -> Vec<(String, Value)> {
    extract_frontmatter_block(markdown)
        .map(|block| parse_frontmatter_block(&block))
        .unwrap_or_default()
}

fn read_str(fields: &[(String, Value)], keys: &[&str]) -> Option<String> {
    for key in keys {
        for (k, v) in fields {
            if k == key {
                if let Value::String(s) = v {
                    let t = s.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
        }
    }
    None
}

fn read_bool(fields: &[(String, Value)], keys: &[&str]) -> Option<bool> {
    for key in keys {
        for (k, v) in fields {
            if k == key {
                if let Value::Bool(b) = v {
                    return Some(*b);
                }
            }
        }
    }
    None
}

// ── Filesystem walking ───────────────────────────────────────────────

fn ancestors(cwd: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut current = PathBuf::from(cwd);
    loop {
        out.push(current.clone());
        if !current.pop() {
            return out;
        }
    }
}

fn is_walkable_dir(parent: &Path, entry: &fs::DirEntry, follow_symlinks: bool) -> bool {
    let ft = match entry.file_type() {
        Ok(ft) => ft,
        Err(_) => return false,
    };
    if ft.is_dir() {
        return true;
    }
    if !follow_symlinks || !ft.is_symlink() {
        return false;
    }
    parent
        .join(entry.file_name())
        .metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

fn is_readable_markdown(parent: &Path, entry: &fs::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy().to_lowercase();
    if !name.ends_with(".md") || name == "skill.md" {
        return false;
    }
    let ft = match entry.file_type() {
        Ok(ft) => ft,
        Err(_) => return false,
    };
    if ft.is_file() {
        return true;
    }
    if !ft.is_symlink() {
        return false;
    }
    parent
        .join(entry.file_name())
        .metadata()
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn collect_skill_paths(
    dir: &Path,
    depth: usize,
    include_md: bool,
    follow_symlinks: bool,
) -> Vec<PathBuf> {
    let skill_path = dir.join("SKILL.md");
    let is_file = if follow_symlinks {
        skill_path.is_file()
    } else {
        skill_path
            .symlink_metadata()
            .map(|m| m.is_file())
            .unwrap_or(false)
    };
    if is_file {
        return vec![skill_path];
    }
    if depth >= 2 {
        return Vec::new();
    }
    let entries: Vec<fs::DirEntry> = match fs::read_dir(dir) {
        Ok(rd) => rd.flatten().collect(),
        Err(_) => return Vec::new(),
    };
    let mut direct_md: Vec<PathBuf> = Vec::new();
    if depth == 0 && include_md {
        let mut names: Vec<_> = entries
            .iter()
            .filter(|e| is_readable_markdown(dir, e))
            .map(|e| e.file_name())
            .collect();
        names.sort();
        direct_md = names.into_iter().map(|n| dir.join(n)).collect();
    }
    let mut subdir_names: Vec<_> = entries
        .iter()
        .filter(|e| is_walkable_dir(dir, e, follow_symlinks))
        .map(|e| e.file_name())
        .collect();
    subdir_names.sort();
    let mut out = direct_md;
    for name in subdir_names {
        out.extend(collect_skill_paths(
            &dir.join(&name),
            depth + 1,
            false,
            follow_symlinks,
        ));
    }
    out
}

fn read_skill_descriptor(path: &Path, scope: &str, namespace: Option<&str>) -> Option<Value> {
    let raw = fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())?;
    let fields = parse_frontmatter(&raw);
    let fallback = if path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase() == "skill.md")
        .unwrap_or(false)
    {
        path.parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
    } else {
        path.file_stem().map(|n| n.to_string_lossy().into_owned())
    }?;
    let unqualified = read_str(&fields, &["name"]).unwrap_or(fallback);
    let name = match namespace {
        Some(ns) if !unqualified.contains(':') => format!("{ns}:{unqualified}"),
        _ => unqualified,
    };
    if name.trim().is_empty() {
        return None;
    }
    let description = read_str(&fields, &["description"]);
    let display_name = read_str(&fields, &["display-name", "displayName", "title"]);
    let short_description = read_str(
        &fields,
        &["short-description", "shortDescription", "summary"],
    );
    let disabled = read_bool(
        &fields,
        &["disable-model-invocation", "disableModelInvocation"],
    )
    .unwrap_or(false);

    let mut descriptor = json!({
        "name": name,
        "path": path.to_string_lossy(),
        "enabled": !disabled,
        "scope": scope,
    });
    if let Some(d) = description {
        descriptor["description"] = json!(d);
    }
    if display_name.is_some() || short_description.is_some() {
        let mut interface = serde_json::Map::new();
        if let Some(d) = display_name {
            interface.insert("displayName".into(), json!(d));
        }
        if let Some(s) = short_description {
            interface.insert("shortDescription".into(), json!(s));
        }
        descriptor["interface"] = Value::Object(interface);
    }
    Some(descriptor)
}

struct SkillRoot {
    path: PathBuf,
    scope: &'static str,
    include_md: bool,
    follow_symlinks: bool,
    namespace: Option<String>,
}

// ── Pi native skill discovery ────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiSkillMode {
    Pi,
    Agents,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiResourceType {
    Extensions,
    Skills,
    Prompts,
    Themes,
}

impl PiResourceType {
    const ALL: [Self; 4] = [
        Self::Extensions,
        Self::Skills,
        Self::Prompts,
        Self::Themes,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Extensions => "extensions",
            Self::Skills => "skills",
            Self::Prompts => "prompts",
            Self::Themes => "themes",
        }
    }

    fn matches_file_name(self, name: &str) -> bool {
        match self {
            Self::Extensions => name.ends_with(".ts") || name.ends_with(".js"),
            Self::Skills | Self::Prompts => name.ends_with(".md"),
            Self::Themes => name.ends_with(".json"),
        }
    }
}

fn trim_defined(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn pi_path_is_absolute(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if Path::new(value).is_absolute() {
        return true;
    }
    if cfg!(windows) {
        let chars: Vec<char> = value.chars().take(3).collect();
        return value.starts_with('/')
            || value.starts_with('\\')
            || (chars.len() >= 3
                && chars[0].is_ascii_alphabetic()
                && chars[1] == ':'
                && matches!(chars[2], '\\' | '/'));
    }
    false
}

fn expand_pi_home_value(value: &str, home: &str) -> String {
    if value == "~" {
        return home.to_string();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return Path::new(home).join(rest).to_string_lossy().into_owned();
    }
    value.to_string()
}

fn pi_environment_value<'a>(
    environment: Option<&'a [(String, String)]>,
    key: &str,
) -> Option<&'a str> {
    environment?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

fn pi_selected_absolute_path(
    environment: Option<&[(String, String)]>,
    key: &str,
) -> Option<String> {
    let value = pi_environment_value(environment, key)?;
    let trimmed = value.trim();
    if trimmed.is_empty() || !pi_path_is_absolute(trimmed) {
        return None;
    }
    Some(trimmed.to_string())
}

fn pi_instance_home_scope(instance_id: &str) -> String {
    let resolved_id = if instance_id.trim().is_empty() {
        "pi"
    } else {
        instance_id.trim()
    };
    format!(
        "instance-{}",
        resolved_id
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn pi_isolated_home_path(state_dir: &Path, instance_id: &str) -> PathBuf {
    state_dir
        .join("provider-homes")
        .join("pi")
        .join(pi_instance_home_scope(instance_id))
}

fn default_pi_sdk_agent_dir(home_dir: &Path) -> PathBuf {
    if let Ok(raw) = std::env::var("PI_CODING_AGENT_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let expanded = expand_pi_home_value(trimmed, &home_dir.to_string_lossy());
            return PathBuf::from(expanded);
        }
    }
    home_dir.join(".pi").join("agent")
}

/// Mirrors `makePiStoragePaths` for the Pi adapter's native skill roots.
fn resolve_pi_native_agent_dir(
    instance_id: &str,
    configured_agent_dir: Option<&str>,
    environment: Option<&[(String, String)]>,
    home_dir: &Path,
    state_dir: &Path,
    sdk_agent_dir: &Path,
) -> PathBuf {
    let boundary = environment.is_some() || instance_id.trim() != "pi";
    let raw_home = pi_environment_value(environment, "HOME")
        .or_else(|| pi_environment_value(environment, "USERPROFILE"));
    let selected_home = raw_home
        .map(str::trim)
        .filter(|value| !value.is_empty() && pi_path_is_absolute(value))
        .map(str::to_string);
    let isolated_home = pi_isolated_home_path(state_dir, instance_id);
    let expansion_home = if boundary {
        selected_home
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| isolated_home.clone())
    } else {
        selected_home
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| home_dir.to_path_buf())
    };
    let raw_configured = trim_defined(configured_agent_dir);
    let configured = raw_configured.and_then(|raw| {
        if raw == "~" || raw.starts_with("~/") {
            Some(PathBuf::from(expand_pi_home_value(
                &raw,
                &expansion_home.to_string_lossy(),
            )))
        } else if !boundary || pi_path_is_absolute(&raw) {
            Some(PathBuf::from(raw))
        } else {
            None
        }
    });
    let selected_agent_dir =
        pi_selected_absolute_path(environment, "PI_CODING_AGENT_DIR").map(PathBuf::from);
    if !boundary && configured.is_none() && selected_agent_dir.is_none() {
        return sdk_agent_dir.to_path_buf();
    }
    configured.or(selected_agent_dir).unwrap_or_else(|| {
        selected_home
            .map(PathBuf::from)
            .unwrap_or(isolated_home)
            .join(".pi")
            .join("agent")
    })
}

fn resolved_skill_agent_dir(
    instance: &crate::provider_instances::ResolvedInstance,
    provider: &str,
    payload_instance_id: Option<&str>,
    payload_agent_dir: Option<&str>,
) -> Option<String> {
    let config_dir = instance
        .config
        .get("agentDir")
        .and_then(Value::as_str)
        .and_then(|value| trim_defined(Some(value)))
        .or_else(|| {
            instance
                .config
                .get("profileDir")
                .and_then(Value::as_str)
                .and_then(|value| trim_defined(Some(value)))
        });
    let parsed = trim_defined(payload_agent_dir);
    let replace = trim_defined(payload_instance_id).is_some() || provider == "pi";
    if replace {
        config_dir
    } else {
        config_dir.or(parsed)
    }
}

fn absolute_skill_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn same_skill_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Some(left), Some(right)) = (canon(left), canon(right)) {
        if left == right {
            return true;
        }
    }
    cfg!(windows)
        && left
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
}

fn pi_git_repo_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        if current.join(".git").exists() {
            return Some(current);
        }
        let parent = current.parent()?;
        if parent == current.as_path() {
            return None;
        }
        current = parent.to_path_buf();
    }
}

fn pi_ancestor_agents_skill_dirs(cwd: &Path) -> Vec<PathBuf> {
    let start = absolute_skill_path(cwd);
    let git_root = pi_git_repo_root(&start);
    let mut dirs = Vec::new();
    let mut current = start;
    loop {
        dirs.push(current.join(".agents").join("skills"));
        if git_root
            .as_ref()
            .is_some_and(|root| same_skill_path(&current, root))
        {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current.as_path() {
            break;
        }
        current = parent.to_path_buf();
    }
    dirs
}

#[derive(Clone, Debug)]
struct PiAutoSkillRoot {
    path: PathBuf,
    mode: PiSkillMode,
    scope: &'static str,
    base_dir: PathBuf,
    rank: i32,
}

fn pi_auto_skill_roots(
    cwd: &Path,
    home_dir: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Vec<PiAutoSkillRoot> {
    let cwd = pi_lexical_normalize(&absolute_skill_path(cwd));
    let home_dir = pi_lexical_normalize(&absolute_skill_path(home_dir));
    let agent_dir = pi_lexical_normalize(&absolute_skill_path(agent_dir));
    let user_agents_skills = home_dir.join(".agents").join("skills");
    let mut candidates = Vec::new();
    if project_trusted {
        let project_base = cwd.join(".pi");
        candidates.push(PiAutoSkillRoot {
            path: project_base.join("skills"),
            mode: PiSkillMode::Pi,
            scope: "project",
            base_dir: project_base,
            rank: 1,
        });
        for agents_dir in pi_ancestor_agents_skill_dirs(&cwd) {
            if same_skill_path(&agents_dir, &user_agents_skills) {
                continue;
            }
            let base_dir = agents_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| agents_dir.clone());
            candidates.push(PiAutoSkillRoot {
                path: agents_dir,
                mode: PiSkillMode::Agents,
                scope: "project",
                base_dir,
                rank: 1,
            });
        }
    }
    candidates.push(PiAutoSkillRoot {
        path: agent_dir.join("skills"),
        mode: PiSkillMode::Pi,
        scope: "user",
        base_dir: agent_dir.clone(),
        rank: 3,
    });
    candidates.push(PiAutoSkillRoot {
        path: user_agents_skills,
        mode: PiSkillMode::Agents,
        scope: "user",
        base_dir: home_dir.join(".agents"),
        rank: 3,
    });

    let mut roots: Vec<PiAutoSkillRoot> = Vec::new();
    for candidate in candidates {
        if roots
            .iter()
            .any(|existing| same_skill_path(&existing.path, &candidate.path))
        {
            continue;
        }
        roots.push(candidate);
    }
    roots
}

fn pi_lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Prefix(_)
            | std::path::Component::RootDir
            | std::path::Component::Normal(_) => out.push(component.as_os_str()),
        }
    }
    out
}

fn pi_strip_verbatim(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

fn pi_canonical_path(path: &Path) -> PathBuf {
    let absolute = pi_lexical_normalize(&absolute_skill_path(path));
    fs::canonicalize(&absolute)
        .map(pi_strip_verbatim)
        .unwrap_or(absolute)
}

fn pi_to_posix(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text
    }
}

fn pi_trust_key(path: &Path) -> String {
    let canonical = pi_canonical_path(path);
    let posix = pi_to_posix(&canonical);
    if cfg!(windows) {
        posix.to_lowercase()
    } else {
        posix
    }
}

// Pi's trust store keys are the exact canonical path strings used by
// `canonicalizePath(resolvePath(cwd))`; unlike resource de-duplication they
// are not case-folded or rewritten to POSIX separators.
fn pi_trust_store_key(path: &Path) -> String {
    pi_canonical_path(path).to_string_lossy().into_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiPathError {
    InvalidUrl,
    InvalidFilePath(&'static str),
    InvalidHost,
    MalformedUri,
}

impl std::fmt::Display for PiPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("Invalid URL"),
            Self::InvalidFilePath(message) => f.write_str(message),
            Self::InvalidHost => {
                let platform = if cfg!(target_os = "macos") {
                    "darwin"
                } else {
                    std::env::consts::OS
                };
                write!(f, "File URL host must be \"localhost\" or empty on {platform}")
            }
            Self::MalformedUri => f.write_str("URI malformed"),
        }
    }
}

impl std::error::Error for PiPathError {}

impl From<PiPathError> for String {
    fn from(error: PiPathError) -> Self {
        error.to_string()
    }
}

fn pi_file_url_to_path(value: &str) -> Result<String, PiPathError> {
    let url = reqwest::Url::parse(value).map_err(|_| PiPathError::InvalidUrl)?;
    if url.scheme() != "file" {
        return Err(PiPathError::InvalidUrl);
    }
    let host = url.host_str().unwrap_or("");
    let pathname = url.path();
    let pipe_normalized = {
        let bytes = pathname.as_bytes();
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b'|'
            && (bytes.len() == 3 || bytes[3] == b'/')
        {
            Some(format!("/{}:{}", &pathname[1..2], &pathname[3..]))
        } else {
            None
        }
    };
    let pathname = pipe_normalized.as_deref().unwrap_or(pathname);
    let bytes = pathname.as_bytes();
    if cfg!(windows) {
        for index in 0..bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let second = bytes[index + 1];
                let third = bytes[index + 2] | 0x20;
                if (second == b'2' && third == b'f') || (second == b'5' && third == b'c') {
                    return Err(PiPathError::InvalidFilePath(
                        "File URL path must not include encoded \\ or / characters",
                    ));
                }
            }
        }
    } else {
        for index in 0..bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let second = bytes[index + 1];
                let third = bytes[index + 2] | 0x20;
                if second == b'2' && third == b'f' {
                    return Err(PiPathError::InvalidFilePath(
                        "File URL path must not include encoded / characters",
                    ));
                }
            }
        }
    }
    if cfg!(windows) {
        let mut converted = pathname.replace('/', "\\");
        if converted.contains('%') {
            converted =
                pi_percent_decode(&converted).ok_or(PiPathError::MalformedUri)?;
        }
        if !host.is_empty() {
            return Ok(format!(r"\\{host}{converted}"));
        }
        let converted_bytes = converted.as_bytes();
        if converted_bytes.len() < 3
            || converted_bytes[0] != b'\\'
            || !converted_bytes[1].is_ascii_alphabetic()
            || converted_bytes[2] != b':'
        {
            return Err(PiPathError::InvalidFilePath(
                "File URL path must be absolute",
            ));
        }
        Ok(converted[1..].to_string())
    } else {
        if !host.is_empty() {
            return Err(PiPathError::InvalidHost);
        }
        if pathname.contains('%') {
            pi_percent_decode(pathname).ok_or(PiPathError::MalformedUri)
        } else {
            Ok(pathname.to_string())
        }
    }
}

fn pi_normalize_path_text(
    input: &str,
    home_dir: &Path,
    trim: bool,
) -> Result<String, PiPathError> {
    let mut value = if trim {
        input.trim().to_string()
    } else {
        input.to_string()
    };
    if cfg!(windows)
        && value.starts_with('/')
        && !value.starts_with("//")
        && !value.contains('\\')
    {
        let without = &value[1..];
        let lower = without.to_ascii_lowercase();
        let without = if lower.starts_with("mnt/") || lower.starts_with("cygdrive/") {
            &without[without.find('/').unwrap_or(0) + 1..]
        } else {
            without
        };
        let mut chars = without.chars();
        if let Some(letter) = chars.next() {
            if letter.is_ascii_alphabetic() {
                let remainder = chars.as_str();
                if remainder.is_empty() || remainder.starts_with('/') {
                    let suffix = remainder
                        .strip_prefix('/')
                        .unwrap_or(remainder)
                        .replace('/', "\\");
                    value = format!("{}:\\{}", letter.to_ascii_uppercase(), suffix);
                }
            }
        }
    }
    let tilde_rest = if value == "~" {
        Some("")
    } else if let Some(rest) = value.strip_prefix("~/") {
        Some(rest)
    } else if cfg!(windows) {
        value.strip_prefix("~\\")
    } else {
        None
    };
    if let Some(rest) = tilde_rest {
        if rest.is_empty() {
            return Ok(home_dir.to_string_lossy().into_owned());
        }
        return Ok(home_dir.join(rest).to_string_lossy().into_owned());
    }
    if value.starts_with("file://") {
        return pi_file_url_to_path(&value);
    }
    Ok(value)
}

fn pi_resolve_path(
    input: &str,
    base_dir: &Path,
    home_dir: &Path,
    trim: bool,
) -> Result<PathBuf, PiPathError> {
    let normalized = pi_normalize_path_text(input, home_dir, trim)?;
    let candidate = PathBuf::from(&normalized);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        base_dir.join(candidate)
    };
    Ok(pi_lexical_normalize(&joined))
}

fn pi_pattern_posix(pattern: &str, home_dir: &Path) -> Result<String, PiPathError> {
    let normalized = pi_normalize_path_text(pattern, home_dir, false)?;
    if cfg!(windows) {
        Ok(normalized.replace('\\', "/"))
    } else {
        Ok(normalized)
    }
}

fn pi_part_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn pi_path_parts(path: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => parts.push(
                prefix
                    .as_os_str()
                    .to_string_lossy()
                    .into_owned(),
            ),
            std::path::Component::RootDir => parts.push("/".to_string()),
            std::path::Component::Normal(part) => {
                parts.push(part.to_string_lossy().into_owned())
            }
            std::path::Component::CurDir | std::path::Component::ParentDir => {}
        }
    }
    parts
}

fn pi_relative_posix(base_dir: &Path, target: &Path) -> String {
    let base = pi_lexical_normalize(&absolute_skill_path(base_dir));
    let target = pi_lexical_normalize(&absolute_skill_path(target));
    let base_parts = pi_path_parts(&base);
    let target_parts = pi_path_parts(&target);
    let mut common = 0usize;
    while common < base_parts.len()
        && common < target_parts.len()
        && pi_part_eq(&base_parts[common], &target_parts[common])
    {
        common += 1;
    }
    if common == 0 {
        return pi_to_posix(&target);
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_parts.len() {
        parts.push("..".to_string());
    }
    for part in &target_parts[common..] {
        parts.push(part.clone());
    }
    parts.join("/")
}

fn pi_regex_escape_char(ch: char) -> String {
    if matches!(
        ch,
        '\\' | '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | ']'
    ) {
        format!("\\{ch}")
    } else {
        ch.to_string()
    }
}

fn pi_glob_to_regex(pattern: &str) -> Option<Regex> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::from("^");
    let mut index = 0usize;
    while index < chars.len() {
        match chars[index] {
            '*' => {
                let mut count = 0usize;
                while index + count < chars.len() && chars[index + count] == '*' {
                    count += 1;
                }
                index += count;
                if count >= 2 {
                    if index < chars.len() && chars[index] == '/' {
                        out.push_str("(?:.*/)?");
                        index += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => {
                out.push_str("[^/]");
                index += 1;
            }
            '[' => {
                if let Some(close) = chars[index + 1..].iter().position(|&ch| ch == ']') {
                    let end = index + 1 + close;
                    let mut class = String::from("[");
                    let mut start = index + 1;
                    if start < end && (chars[start] == '!' || chars[start] == '^') {
                        class.push('^');
                        start += 1;
                    }
                    for &ch in &chars[start..end] {
                        match ch {
                            '\\' => class.push_str("\\\\"),
                            ']' => class.push_str("\\]"),
                            '^' => class.push_str("\\^"),
                            _ => class.push(ch),
                        }
                    }
                    class.push(']');
                    out.push_str(&class);
                    index = end + 1;
                } else {
                    out.push_str("\\[");
                    index += 1;
                }
            }
            other => {
                out.push_str(&pi_regex_escape_char(other));
                index += 1;
            }
        }
    }
    out.push('$');
    Regex::new(&out).ok()
}

fn pi_minimatch(value: &str, pattern: &str) -> bool {
    pi_glob_to_regex(pattern)
        .map(|regex| regex.is_match(value))
        .unwrap_or(false)
}

fn pi_matches_any_pattern(
    file_path: &Path,
    patterns: &[String],
    base_dir: &Path,
    home_dir: &Path,
) -> Result<bool, PiPathError> {
    if patterns.is_empty() {
        return Ok(false);
    }
    let file_posix = pi_to_posix(file_path);
    let rel = pi_relative_posix(base_dir, file_path);
    let name = file_path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_skill_file = name == "SKILL.md";
    let parent = file_path.parent();
    let parent_rel = parent
        .map(|path| pi_relative_posix(base_dir, path))
        .unwrap_or_default();
    let parent_name = parent
        .and_then(Path::file_name)
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parent_posix = parent.map(pi_to_posix).unwrap_or_default();
    for pattern in patterns {
        let normalized = pi_pattern_posix(pattern, home_dir)?;
        if pi_minimatch(&rel, &normalized)
            || pi_minimatch(&name, &normalized)
            || pi_minimatch(&file_posix, &normalized)
            || (is_skill_file
                && (pi_minimatch(&parent_rel, &normalized)
                    || pi_minimatch(&parent_name, &normalized)
                    || pi_minimatch(&parent_posix, &normalized)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pi_normalize_exact_pattern(pattern: &str, home_dir: &Path) -> Result<String, PiPathError> {
    let stripped = pattern
        .strip_prefix("./")
        .or_else(|| pattern.strip_prefix(".\\"))
        .unwrap_or(pattern);
    pi_pattern_posix(stripped, home_dir)
}

fn pi_matches_any_exact_pattern(
    file_path: &Path,
    patterns: &[String],
    base_dir: &Path,
    home_dir: &Path,
) -> Result<bool, PiPathError> {
    if patterns.is_empty() {
        return Ok(false);
    }
    let file_posix = pi_to_posix(file_path);
    let rel = pi_relative_posix(base_dir, file_path);
    let name = file_path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_skill_file = name == "SKILL.md";
    let parent = file_path.parent();
    let parent_rel = parent
        .map(|path| pi_relative_posix(base_dir, path))
        .unwrap_or_default();
    let parent_posix = parent.map(pi_to_posix).unwrap_or_default();
    for pattern in patterns {
        let normalized = pi_normalize_exact_pattern(pattern, home_dir)?;
        if normalized == rel
            || normalized == file_posix
            || (is_skill_file && (normalized == parent_rel || normalized == parent_posix))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn pi_is_pattern_entry(entry: &str) -> bool {
    entry.starts_with('!')
        || entry.starts_with('+')
        || entry.starts_with('-')
        || entry.contains('*')
        || entry.contains('?')
}

fn pi_overrides(entries: &[String]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut excludes = Vec::new();
    let mut force_includes = Vec::new();
    let mut force_excludes = Vec::new();
    for entry in entries {
        if let Some(rest) = entry.strip_prefix('!') {
            excludes.push(rest.to_string());
        } else if let Some(rest) = entry.strip_prefix('+') {
            force_includes.push(rest.to_string());
        } else if let Some(rest) = entry.strip_prefix('-') {
            force_excludes.push(rest.to_string());
        }
    }
    (excludes, force_includes, force_excludes)
}

fn pi_apply_patterns(
    all_files: &[PathBuf],
    patterns: &[String],
    base_dir: &Path,
    home_dir: &Path,
) -> Result<HashSet<PathBuf>, PiPathError> {
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    let mut force_includes = Vec::new();
    let mut force_excludes = Vec::new();
    for pattern in patterns {
        if let Some(rest) = pattern.strip_prefix('+') {
            force_includes.push(rest.to_string());
        } else if let Some(rest) = pattern.strip_prefix('-') {
            force_excludes.push(rest.to_string());
        } else if let Some(rest) = pattern.strip_prefix('!') {
            excludes.push(rest.to_string());
        } else {
            includes.push(pattern.clone());
        }
    }
    let mut result: Vec<PathBuf> = if includes.is_empty() {
        all_files.to_vec()
    } else {
        let mut matched = Vec::new();
        for file in all_files {
            if pi_matches_any_pattern(file, &includes, base_dir, home_dir)? {
                matched.push(file.clone());
            }
        }
        matched
    };
    if !excludes.is_empty() {
        let mut retained = Vec::new();
        for file in result {
            if !pi_matches_any_pattern(&file, &excludes, base_dir, home_dir)? {
                retained.push(file);
            }
        }
        result = retained;
    }
    if !force_includes.is_empty() {
        for file in all_files {
            if !result.contains(file)
                && pi_matches_any_exact_pattern(file, &force_includes, base_dir, home_dir)?
            {
                result.push(file.clone());
            }
        }
    }
    if !force_excludes.is_empty() {
        let mut retained = Vec::new();
        for file in result {
            if !pi_matches_any_exact_pattern(&file, &force_excludes, base_dir, home_dir)? {
                retained.push(file);
            }
        }
        result = retained;
    }
    Ok(result.into_iter().collect())
}

fn pi_is_enabled_by_overrides(
    file_path: &Path,
    entries: &[String],
    base_dir: &Path,
    home_dir: &Path,
) -> Result<bool, PiPathError> {
    let (excludes, force_includes, force_excludes) = pi_overrides(entries);
    let mut enabled = true;
    if !excludes.is_empty()
        && pi_matches_any_pattern(file_path, &excludes, base_dir, home_dir)?
    {
        enabled = false;
    }
    if !force_includes.is_empty()
        && pi_matches_any_exact_pattern(file_path, &force_includes, base_dir, home_dir)?
    {
        enabled = true;
    }
    if !force_excludes.is_empty()
        && pi_matches_any_exact_pattern(file_path, &force_excludes, base_dir, home_dir)?
    {
        enabled = false;
    }
    Ok(enabled)
}

fn pi_migrate_settings(value: &mut Value) {
    let Some(record) = value.as_object_mut() else {
        return;
    };
    if let Some(skills_value) = record.get("skills").cloned() {
        if let Some(skills) = skills_value.as_object() {
            if record.get("enableSkillCommands").is_none() {
                if let Some(enable) = skills.get("enableSkillCommands").cloned() {
                    record.insert("enableSkillCommands".to_string(), enable);
                }
            }
            if let Some(directories) = skills
                .get("customDirectories")
                .and_then(Value::as_array)
                .filter(|entries| !entries.is_empty())
                .cloned()
            {
                record.insert("skills".to_string(), Value::Array(directories));
            } else {
                record.remove("skills");
            }
        }
    }
}

const PI_SETTINGS_LOCK_MAX_ATTEMPTS: usize = 10;
const PI_SETTINGS_LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);
const PI_SETTINGS_LOCK_STALE_AFTER: std::time::Duration = std::time::Duration::from_millis(10_000);

struct PiSettingsLock {
    path: PathBuf,
    released: bool,
}

impl PiSettingsLock {
    fn release(&mut self) -> Result<(), std::io::Error> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        match fs::remove_dir(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Drop for PiSettingsLock {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            let _ = fs::remove_dir(&self.path);
        }
    }
}

enum PiSettingsLockAttempt {
    Acquired(PiSettingsLock),
    Busy,
    Failed,
}

fn pi_settings_lock_path(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

fn pi_settings_lock_is_stale(metadata: &fs::Metadata) -> Option<bool> {
    let modified = metadata.modified().ok()?;
    Some(
        std::time::SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|elapsed| elapsed > PI_SETTINGS_LOCK_STALE_AFTER),
    )
}

fn pi_settings_lock_create(lock_path: &Path) -> PiSettingsLockAttempt {
    match fs::create_dir(lock_path) {
        Ok(()) => PiSettingsLockAttempt::Acquired(PiSettingsLock {
            path: lock_path.to_path_buf(),
            released: false,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            PiSettingsLockAttempt::Busy
        }
        Err(_) => PiSettingsLockAttempt::Failed,
    }
}

fn pi_settings_lock_attempt(lock_path: &Path) -> PiSettingsLockAttempt {
    match fs::create_dir(lock_path) {
        Ok(()) => PiSettingsLockAttempt::Acquired(PiSettingsLock {
            path: lock_path.to_path_buf(),
            released: false,
        }),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = match fs::metadata(lock_path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return pi_settings_lock_create(lock_path);
                }
                Err(_) => return PiSettingsLockAttempt::Failed,
            };
            match pi_settings_lock_is_stale(&metadata) {
                Some(true) => {
                    match fs::remove_dir(lock_path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return PiSettingsLockAttempt::Failed,
                    }
                    pi_settings_lock_create(lock_path)
                }
                Some(false) => PiSettingsLockAttempt::Busy,
                None => PiSettingsLockAttempt::Failed,
            }
        }
        Err(_) => PiSettingsLockAttempt::Failed,
    }
}

fn pi_settings_lock_acquire(path: &Path) -> Option<PiSettingsLock> {
    let lock_path = pi_settings_lock_path(path);
    for attempt in 1..=PI_SETTINGS_LOCK_MAX_ATTEMPTS {
        match pi_settings_lock_attempt(&lock_path) {
            PiSettingsLockAttempt::Acquired(lock) => return Some(lock),
            PiSettingsLockAttempt::Failed => return None,
            PiSettingsLockAttempt::Busy => {
                if attempt == PI_SETTINGS_LOCK_MAX_ATTEMPTS {
                    return None;
                }
                std::thread::sleep(PI_SETTINGS_LOCK_RETRY_DELAY);
            }
        }
    }
    None
}

fn pi_settings_record(path: &Path) -> Option<serde_json::Map<String, Value>> {
    if !path.exists() {
        return None;
    }
    let mut lock = pi_settings_lock_acquire(path)?;
    let parsed = (|| {
        let raw = fs::read_to_string(path).ok()?;
        let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let mut value: Value = serde_json::from_str(raw).ok()?;
        pi_migrate_settings(&mut value);
        value.as_object().cloned()
    })();
    if lock.release().is_err() {
        return None;
    }
    parsed
}

fn pi_settings_resource_entries(
    record: Option<&serde_json::Map<String, Value>>,
    resource_type: PiResourceType,
) -> Vec<String> {
    record
        .and_then(|settings| settings.get(resource_type.key()))
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn pi_trust_store_decision(agent_dir: &Path, cwd: &str) -> Result<Option<bool>, String> {
    let trust_path = pi_lexical_normalize(&absolute_skill_path(agent_dir)).join("trust.json");
    let raw = match fs::read_to_string(&trust_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Failed to read trust store {}: {}",
                trust_path.display(),
                error
            ));
        }
    };
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: Value = serde_json::from_str(raw).map_err(|error| {
        format!(
            "Failed to read trust store {}: {}",
            trust_path.display(),
            error
        )
    })?;
    let record = value.as_object().ok_or_else(|| {
        format!(
            "Invalid trust store {}: expected an object",
            trust_path.display()
        )
    })?;
    let mut decisions: HashMap<String, bool> = HashMap::new();
    for (key, decision) in record {
        match decision {
            Value::Bool(flag) => {
                decisions.insert(pi_trust_store_key(Path::new(key)), *flag);
            }
            Value::Null => {}
            _ => {
                return Err(format!(
                    "Invalid trust store {}: value for {} must be true, false, or null",
                    trust_path.display(),
                    serde_json::to_string(key).unwrap_or_else(|_| format!("{key:?}"))
                ));
            }
        }
    }
    let mut current = pi_canonical_path(Path::new(cwd));
    loop {
        if let Some(decision) = decisions.get(&pi_trust_store_key(&current)) {
            return Ok(Some(*decision));
        }
        let parent = match current.parent() {
            Some(parent) if parent != current => parent.to_path_buf(),
            _ => return Ok(None),
        };
        current = parent;
    }
}

fn pi_has_trust_requiring_project_resources(cwd: &str, home_dir: &Path) -> bool {
    let cwd_path = pi_canonical_path(Path::new(cwd));
    let home_path = pi_canonical_path(home_dir);
    let user_agents_skills = home_path.join(".agents").join("skills");
    let config_dir = cwd_path.join(".pi");
    for entry in [
        "settings.json",
        "mcp.json",
        "extensions",
        "skills",
        "prompts",
        "themes",
        "SYSTEM.md",
        "APPEND_SYSTEM.md",
    ] {
        if config_dir.join(entry).exists() {
            return true;
        }
    }
    let mut current = cwd_path;
    loop {
        let agents_skills = current.join(".agents").join("skills");
        if !same_skill_path(&agents_skills, &user_agents_skills) && agents_skills.exists() {
            return true;
        }
        let parent = match current.parent() {
            Some(parent) if parent != current => parent.to_path_buf(),
            _ => return false,
        };
        current = parent;
    }
}

fn resolve_pi_project_trusted(
    cwd: &str,
    home_dir: &Path,
    agent_dir: &Path,
) -> Result<bool, String> {
    if !pi_has_trust_requiring_project_resources(cwd, home_dir) {
        return Ok(true);
    }
    if let Some(decision) = pi_trust_store_decision(agent_dir, cwd)? {
        return Ok(decision);
    }
    let settings = pi_settings_record(
        &pi_lexical_normalize(&absolute_skill_path(agent_dir)).join("settings.json"),
    );
    match settings
        .as_ref()
        .and_then(|record| record.get("defaultProjectTrust"))
        .and_then(Value::as_str)
    {
        Some("always") => Ok(true),
        _ => Ok(false),
    }
}

const PI_IGNORE_FILE_NAMES: &[&str] = &[".gitignore", ".ignore", ".fdignore"];

struct PiIgnoreRule {
    regex: Regex,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

fn pi_ignore_rule_from_line(line: &str, prefix: &str) -> Option<PiIgnoreRule> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("\\#") {
        return None;
    }
    let mut pattern = line;
    let mut negated = false;
    if let Some(rest) = pattern.strip_prefix('!') {
        negated = true;
        pattern = rest;
    } else if let Some(rest) = pattern.strip_prefix("\\!") {
        pattern = rest;
    }
    if let Some(rest) = pattern.strip_prefix('/') {
        pattern = rest;
    }
    let mut pattern = format!("{prefix}{pattern}");
    let dir_only = pattern.ends_with('/');
    if dir_only {
        pattern.pop();
    }
    if let Some(rest) = pattern.strip_prefix("\\#") {
        pattern = format!("#{rest}");
    }
    if pattern.is_empty() {
        return None;
    }
    let anchored = pattern.contains('/');
    let regex = pi_glob_to_regex(&pattern)?;
    Some(PiIgnoreRule {
        regex,
        negated,
        dir_only,
        anchored,
    })
}

fn pi_add_ignore_rules(dir: &Path, root: &Path, rules: &mut Vec<PiIgnoreRule>) {
    let relative_dir = pi_relative_posix(root, dir);
    let prefix = if relative_dir.is_empty() {
        String::new()
    } else {
        format!("{relative_dir}/")
    };
    for filename in PI_IGNORE_FILE_NAMES {
        let Ok(content) = fs::read_to_string(dir.join(filename)) else {
            continue;
        };
        for line in content.lines() {
            if let Some(rule) = pi_ignore_rule_from_line(line, &prefix) {
                rules.push(rule);
            }
        }
    }
}

fn pi_is_ignored(
    rules: &[PiIgnoreRule],
    relative_path: &str,
    name: &str,
    is_dir: bool,
) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        let matched = if rule.anchored {
            rule.regex.is_match(relative_path)
        } else {
            rule.regex.is_match(name)
        };
        if matched {
            ignored = !rule.negated;
        }
    }
    ignored
}

fn collect_pi_skill_files_in(
    dir: &Path,
    root: &Path,
    mode: PiSkillMode,
    ignore_rules: &mut Vec<PiIgnoreRule>,
    out: &mut Vec<PathBuf>,
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    pi_add_ignore_rules(dir, root, ignore_rules);
    let mut entries: Vec<fs::DirEntry> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in &entries {
        if entry.file_name().to_string_lossy() == "SKILL.md" {
            let full = dir.join(entry.file_name());
            if fs::metadata(&full)
                .map(|meta| meta.is_file())
                .unwrap_or(false)
            {
                let relative = pi_relative_posix(root, &full);
                if !pi_is_ignored(ignore_rules, &relative, "SKILL.md", false) {
                    out.push(full);
                    return;
                }
            }
        }
    }
    for entry in entries {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') || name_text == "node_modules" {
            continue;
        }
        let full = dir.join(&name);
        let Ok(metadata) = fs::metadata(&full) else {
            continue;
        };
        let relative = pi_relative_posix(root, &full);
        if metadata.is_file() {
            if name_text.ends_with(".md")
                && ((mode == PiSkillMode::Pi && dir == root)
                    || (mode == PiSkillMode::Agents && dir != root))
                && !pi_is_ignored(ignore_rules, &relative, name_text.as_ref(), false)
            {
                out.push(full);
            }
            continue;
        }
        if metadata.is_dir() {
            if pi_is_ignored(ignore_rules, &relative, name_text.as_ref(), true) {
                continue;
            }
            collect_pi_skill_files_in(&full, root, mode, ignore_rules, out);
        }
    }
}

fn collect_pi_skill_files(root: &Path, mode: PiSkillMode) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut ignore_rules = Vec::new();
    collect_pi_skill_files_in(root, root, mode, &mut ignore_rules, &mut out);
    out
}

fn collect_pi_files_in(
    dir: &Path,
    root: &Path,
    resource_type: PiResourceType,
    ignore_rules: &mut Vec<PiIgnoreRule>,
    out: &mut Vec<PathBuf>,
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    pi_add_ignore_rules(dir, root, ignore_rules);
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') || name_text == "node_modules" {
            continue;
        }
        let full = dir.join(&name);
        let Ok(metadata) = fs::metadata(&full) else {
            continue;
        };
        let relative = pi_relative_posix(root, &full);
        if metadata.is_dir() {
            if pi_is_ignored(ignore_rules, &relative, name_text.as_ref(), true) {
                continue;
            }
            collect_pi_files_in(&full, root, resource_type, ignore_rules, out);
        } else if metadata.is_file()
            && resource_type.matches_file_name(&name_text)
            && !pi_is_ignored(ignore_rules, &relative, name_text.as_ref(), false)
        {
            out.push(full);
        }
    }
}

fn pi_resolve_extension_entries(dir: &Path) -> Option<Vec<PathBuf>> {
    let manifest = pi_read_pi_manifest(dir);
    if let Some(entries) = manifest
        .as_ref()
        .and_then(|manifest| manifest.get("extensions"))
        .and_then(pi_manifest_entries)
        .filter(|entries| !entries.is_empty())
    {
        let mut resolved = Vec::new();
        for entry in entries {
            let candidate = Path::new(&entry);
            let joined = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                dir.join(candidate)
            };
            let normalized = pi_lexical_normalize(&joined);
            if normalized.exists() {
                resolved.push(normalized);
            }
        }
        if !resolved.is_empty() {
            return Some(resolved);
        }
    }
    let index_ts = dir.join("index.ts");
    if index_ts.exists() {
        return Some(vec![index_ts]);
    }
    let index_js = dir.join("index.js");
    if index_js.exists() {
        return Some(vec![index_js]);
    }
    None
}

fn collect_pi_auto_extension_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return entries;
    }
    if let Some(root_entries) = pi_resolve_extension_entries(dir) {
        return root_entries;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return entries;
    };
    let mut ignore_rules = Vec::new();
    pi_add_ignore_rules(dir, dir, &mut ignore_rules);
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') || name_text == "node_modules" {
            continue;
        }
        let full = dir.join(&name);
        let Ok(metadata) = fs::metadata(&full) else {
            continue;
        };
        let relative = pi_relative_posix(dir, &full);
        if pi_is_ignored(&ignore_rules, &relative, name_text.as_ref(), metadata.is_dir()) {
            continue;
        }
        if metadata.is_file() && PiResourceType::Extensions.matches_file_name(&name_text) {
            entries.push(full);
        } else if metadata.is_dir() {
            if let Some(resolved_entries) = pi_resolve_extension_entries(&full) {
                entries.extend(resolved_entries);
            }
        }
    }
    entries
}

fn collect_pi_auto_file_entries(dir: &Path, resource_type: PiResourceType) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return entries;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return entries;
    };
    let mut ignore_rules = Vec::new();
    pi_add_ignore_rules(dir, dir, &mut ignore_rules);
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.starts_with('.') || name_text == "node_modules" {
            continue;
        }
        let full = dir.join(&name);
        let Ok(metadata) = fs::metadata(&full) else {
            continue;
        };
        if !metadata.is_file()
            || !resource_type.matches_file_name(&name_text)
            || pi_is_ignored(&ignore_rules, &name_text, name_text.as_ref(), false)
        {
            continue;
        }
        entries.push(full);
    }
    entries
}

fn collect_pi_resource_files(dir: &Path, resource_type: PiResourceType) -> Vec<PathBuf> {
    match resource_type {
        PiResourceType::Skills => collect_pi_skill_files(dir, PiSkillMode::Pi),
        PiResourceType::Extensions => collect_pi_auto_extension_entries(dir),
        PiResourceType::Prompts | PiResourceType::Themes => {
            let mut out = Vec::new();
            if !dir.exists() {
                return out;
            }
            let mut ignore_rules = Vec::new();
            collect_pi_files_in(dir, dir, resource_type, &mut ignore_rules, &mut out);
            out
        }
    }
}

fn extract_pi_frontmatter_block(markdown: &str) -> Option<String> {
    let stripped = markdown.strip_prefix('\u{feff}').unwrap_or(markdown);
    let normalized = stripped.replace("\r\n", "\n").replace('\r', "\n");
    if !normalized.starts_with("---") {
        return None;
    }
    let end = normalized[3..].find("\n---").map(|index| index + 3)?;
    if end <= 4 {
        return Some(String::new());
    }
    Some(normalized[4..end].to_string())
}

fn pi_frontmatter_yaml_invalid(block: &str) -> bool {
    for line in block.split('\n') {
        if line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(colon) = trimmed.find(':') else {
            return true;
        };
        if colon == 0 {
            return true;
        }
        let value = trimmed[colon + 1..].trim();
        if value.is_empty() || matches!(value, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
            continue;
        }
        if value.starts_with('"') {
            if value.len() < 2 || !value.ends_with('"') {
                return true;
            }
            continue;
        }
        if value.starts_with('\'') {
            if value.len() < 2 || !value.ends_with('\'') {
                return true;
            }
            continue;
        }
        if value.starts_with('[') || value.starts_with('{') {
            continue;
        }
        if value.contains(": ") || value.ends_with(':') {
            return true;
        }
    }
    false
}

fn parse_pi_frontmatter(markdown: &str) -> Option<Vec<(String, Value)>> {
    let Some(block) = extract_pi_frontmatter_block(markdown) else {
        return Some(Vec::new());
    };
    if pi_frontmatter_yaml_invalid(&block) {
        return None;
    }
    Some(parse_frontmatter_block(&block))
}

fn read_pi_skill_descriptor(path: &Path, scope: &str) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let fields = parse_pi_frontmatter(&raw)?;
    let description = read_str(&fields, &["description"])?;
    let fallback = path
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().trim().to_string())
        .filter(|name| !name.is_empty())?;
    let name = read_str(&fields, &["name"]).unwrap_or(fallback);
    if name.trim().is_empty() {
        return None;
    }
    let disabled = read_bool(&fields, &["disable-model-invocation"]).unwrap_or(false);
    Some(json!({
        "name": name,
        "description": description,
        "path": path.to_string_lossy(),
        "enabled": !disabled,
        "scope": scope,
    }))
}

struct PiSkillResource {
    path: PathBuf,
    source: String,
    rank: i32,
    enabled: bool,
}

struct PiSkillAccumulator {
    resources: Vec<PiSkillResource>,
    seen_paths: HashSet<PathBuf>,
}

impl PiSkillAccumulator {
    fn new() -> Self {
        Self {
            resources: Vec::new(),
            seen_paths: HashSet::new(),
        }
    }

    fn add(&mut self, path: PathBuf, source: impl Into<String>, rank: i32, enabled: bool) {
        if !self.seen_paths.insert(path.clone()) {
            return;
        }
        self.resources.push(PiSkillResource {
            path,
            source: source.into(),
            rank,
            enabled,
        });
    }
}

fn pi_collect_local_resource_files(
    entries: &[String],
    resource_type: PiResourceType,
    base_dir: &Path,
    home_dir: &Path,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut plain: Vec<&str> = Vec::new();
    let mut patterns: Vec<String> = Vec::new();
    for entry in entries {
        if pi_is_pattern_entry(entry) {
            patterns.push(entry.clone());
        } else {
            plain.push(entry.as_str());
        }
    }
    let mut all_files: Vec<PathBuf> = Vec::new();
    for entry in plain {
        let resolved = pi_resolve_path(entry, base_dir, home_dir, true)?;
        let Ok(metadata) = fs::metadata(&resolved) else {
            continue;
        };
        if metadata.is_file() {
            all_files.push(resolved);
        } else if metadata.is_dir() {
            all_files.extend(collect_pi_resource_files(&resolved, resource_type));
        }
    }
    let enabled = pi_apply_patterns(&all_files, &patterns, base_dir, home_dir)?;
    Ok(all_files
        .into_iter()
        .map(|file| {
            let is_enabled = enabled.contains(&file);
            (file, is_enabled)
        })
        .collect())
}

struct PiAutoResourceRoot {
    path: PathBuf,
    scope: &'static str,
    base_dir: PathBuf,
}

fn pi_auto_resource_roots(
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
    resource_type: PiResourceType,
) -> Vec<PiAutoResourceRoot> {
    let mut roots = Vec::new();
    if project_trusted {
        let project_base = cwd.join(".pi");
        roots.push(PiAutoResourceRoot {
            path: project_base.join(resource_type.key()),
            scope: "project",
            base_dir: project_base,
        });
    }
    roots.push(PiAutoResourceRoot {
        path: agent_dir.join(resource_type.key()),
        scope: "user",
        base_dir: agent_dir.to_path_buf(),
    });
    roots
}

fn pi_auto_resource_files(path: &Path, resource_type: PiResourceType) -> Vec<PathBuf> {
    match resource_type {
        PiResourceType::Extensions => collect_pi_auto_extension_entries(path),
        PiResourceType::Prompts | PiResourceType::Themes => {
            collect_pi_auto_file_entries(path, resource_type)
        }
        PiResourceType::Skills => collect_pi_skill_files(path, PiSkillMode::Pi),
    }
}

fn pi_skill_resources(
    cwd: &str,
    home_dir: &Path,
    agent_dir: &Path,
    project_trusted: bool,
    environment: &[(String, String)],
) -> Result<Vec<PiSkillResource>, String> {
    let cwd_path = pi_lexical_normalize(&absolute_skill_path(Path::new(cwd)));
    let home_path = pi_lexical_normalize(&absolute_skill_path(home_dir));
    let agent_path = pi_lexical_normalize(&absolute_skill_path(agent_dir));
    let project_base = cwd_path.join(".pi");
    let global_base = agent_path.clone();
    let global_settings = pi_settings_record(&global_base.join("settings.json"));
    let project_settings = if project_trusted {
        pi_settings_record(&project_base.join("settings.json"))
    } else {
        None
    };

    let mut accumulator = PiSkillAccumulator::new();
    pi_package_skill_resources(
        &cwd_path,
        &home_path,
        &agent_path,
        project_trusted,
        global_settings.as_ref(),
        project_settings.as_ref(),
        environment,
        &mut accumulator,
    )?;
    for resource_type in PiResourceType::ALL {
        let global_entries = pi_settings_resource_entries(global_settings.as_ref(), resource_type);
        let project_entries = if project_trusted {
            pi_settings_resource_entries(project_settings.as_ref(), resource_type)
        } else {
            Vec::new()
        };
        if project_trusted {
            let entries = pi_collect_local_resource_files(
                &project_entries,
                resource_type,
                &project_base,
                &home_path,
            )?;
            if resource_type == PiResourceType::Skills {
                for (file, enabled) in entries {
                    accumulator.add(file, "local", 0, enabled);
                }
            }
        }
        let entries = pi_collect_local_resource_files(
            &global_entries,
            resource_type,
            &global_base,
            &home_path,
        )?;
        if resource_type == PiResourceType::Skills {
            for (file, enabled) in entries {
                accumulator.add(file, "local", 2, enabled);
            }
            for root in pi_auto_skill_roots(&cwd_path, &home_path, &agent_path, project_trusted) {
                let overrides = if root.scope == "project" {
                    &project_entries
                } else {
                    &global_entries
                };
                for file in collect_pi_skill_files(&root.path, root.mode) {
                    let enabled =
                        pi_is_enabled_by_overrides(&file, overrides, &root.base_dir, &home_path)?;
                    accumulator.add(file, "auto", root.rank, enabled);
                }
            }
        } else {
            for root in pi_auto_resource_roots(
                &cwd_path,
                &agent_path,
                project_trusted,
                resource_type,
            ) {
                let overrides = if root.scope == "project" {
                    &project_entries
                } else {
                    &global_entries
                };
                for file in pi_auto_resource_files(&root.path, resource_type) {
                    pi_is_enabled_by_overrides(&file, overrides, &root.base_dir, &home_path)?;
                }
            }
        }
    }

    let mut resources = accumulator.resources;
    resources.sort_by_key(|resource| resource.rank);
    let mut seen = HashSet::new();
    resources.retain(|resource| seen.insert(pi_trust_key(&resource.path)));
    Ok(resources)
}

fn pi_skill_files_for_resource(path: &Path) -> Vec<PathBuf> {
    let Ok(metadata) = fs::metadata(path) else {
        return Vec::new();
    };
    if metadata.is_file() {
        if path.to_string_lossy().ends_with(".md") {
            vec![path.to_path_buf()]
        } else {
            Vec::new()
        }
    } else if metadata.is_dir() {
        collect_pi_skill_files(path, PiSkillMode::Pi)
    } else {
        Vec::new()
    }
}

fn native_pi_skills_with_environment(
    cwd: &str,
    home_dir: &Path,
    agent_dir: &Path,
    environment: &[(String, String)],
) -> Result<Vec<Value>, String> {
    let project_trusted = resolve_pi_project_trusted(cwd, home_dir, agent_dir)?;
    let resources = pi_skill_resources(cwd, home_dir, agent_dir, project_trusted, environment)?;
    let mut out = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut real_paths: HashSet<PathBuf> = HashSet::new();
    for resource in resources {
        if !resource.enabled {
            continue;
        }
        for file in pi_skill_files_for_resource(&resource.path) {
            let real_path = canon(&file).unwrap_or_else(|| file.clone());
            if real_paths.contains(&real_path) {
                continue;
            }
            let Some(descriptor) = read_pi_skill_descriptor(&file, &resource.source) else {
                continue;
            };
            let Some(name) = descriptor
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            if seen_names.contains(&name) {
                continue;
            }
            real_paths.insert(real_path);
            seen_names.insert(name);
            out.push(descriptor);
        }
    }
    Ok(out)
}

#[allow(dead_code)]
fn native_pi_skills(cwd: &str, home_dir: &Path, agent_dir: &Path) -> Vec<Value> {
    let environment = crate::provider_env::sanitized_provider_environment();
    native_pi_skills_with_environment(cwd, home_dir, agent_dir, &environment).unwrap_or_else(
        |error| {
            eprintln!(
                "provider-native skill discovery failed; serving the Synara skills catalog only: {}",
                error
            );
            Vec::new()
        },
    )
}

fn pi_package_process_environment(
    instance: &crate::provider_instances::ResolvedInstance,
) -> Vec<(String, String)> {
    let mut environment = crate::provider_cache::provider_process_environment(instance)
        .unwrap_or_else(|_| crate::provider_env::sanitized_provider_environment());
    environment.retain(|(key, _)| {
        !key.starts_with("SYNARA_")
            && !crate::provider_env::PROVIDER_CREDENTIAL_KEYS
                .iter()
                .any(|candidate| {
                    if cfg!(windows) {
                        key.eq_ignore_ascii_case(candidate)
                    } else {
                        key == candidate
                    }
                })
    });
    if pi_environment_raw_value(&environment, "PI_OFFLINE").is_none() {
        let configured = crate::provider_instances::instance_start_environment(instance)
            .into_iter()
            .find(|(key, _)| {
                if cfg!(windows) {
                    key.eq_ignore_ascii_case("PI_OFFLINE")
                } else {
                    key == "PI_OFFLINE"
                }
            });
        if let Some(entry) = configured {
            environment.push(entry);
        } else if let Ok(value) = std::env::var("PI_OFFLINE") {
            environment.push(("PI_OFFLINE".to_string(), value));
        }
    }
    environment
}

// ── Pi package-provided skills ───────────────────────────────────────

const PI_PACKAGE_RESOURCE_RANK: i32 = 4;
const PI_PACKAGE_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Clone, Debug)]
struct PiNpmCommand {
    command: String,
    args: Vec<String>,
}

impl Default for PiNpmCommand {
    fn default() -> Self {
        Self {
            command: "npm".to_string(),
            args: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct PiNpmSource {
    spec: String,
    name: String,
    range: Option<String>,
}

#[derive(Clone, Debug)]
struct PiGitSource {
    repo: String,
    host: String,
    path: String,
    ref_: Option<String>,
}

#[derive(Clone, Debug)]
enum PiPackageSource {
    Npm(PiNpmSource),
    Git(PiGitSource),
    Local { path: String },
}

#[derive(Clone, Debug)]
struct PiConfiguredPackage {
    source: String,
    filter: Option<Value>,
    scope: &'static str,
    identity: String,
    autoload_false: bool,
}

fn pi_environment_raw_value<'a>(
    environment: &'a [(String, String)],
    key: &str,
) -> Option<&'a str> {
    environment
        .iter()
        .find(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case(key)
            } else {
                name == key
            }
        })
        .map(|(_, value)| value.as_str())
}

fn pi_offline_flag_value(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
}

fn pi_package_offline_enabled(environment: &[(String, String)]) -> bool {
    if let Some(value) = pi_environment_raw_value(environment, "PI_OFFLINE") {
        return pi_offline_flag_value(value);
    }
    std::env::var("PI_OFFLINE")
        .ok()
        .is_some_and(|value| pi_offline_flag_value(&value))
}

fn pi_source_is_local(value: &str) -> bool {
    let trimmed = value.trim();
    ![
        "npm:", "git:", "github:", "http:", "https:", "ssh:", "builtin:",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

fn pi_parse_npm_spec(spec: &str) -> (String, Option<String>) {
    let trimmed = spec;
    let version_separator = if trimmed.starts_with('@') {
        trimmed[1..].find('@').map(|index| index + 1)
    } else {
        trimmed.find('@').filter(|index| *index > 0)
    };
    let Some(index) = version_separator else {
        return (trimmed.to_string(), None);
    };
    let name = trimmed[..index].to_string();
    let version = &trimmed[index + 1..];
    if name.is_empty() || version.is_empty() {
        return (trimmed.to_string(), None);
    }
    (name, Some(version.to_string()))
}

fn pi_percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = (bytes[index + 1] as char).to_digit(16)?;
            let low = (bytes[index + 2] as char).to_digit(16)?;
            out.push(((high << 4) | low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn pi_git_install_part_unsafe(value: &str, allow_slash: bool) -> bool {
    let Some(decoded) = pi_percent_decode(value) else {
        return true;
    };
    for candidate in [value, decoded.as_str()] {
        if candidate.contains('\0') || candidate.contains('\\') || candidate.starts_with('/') {
            return true;
        }
        if !allow_slash && candidate.contains('/') {
            return true;
        }
        if candidate.split('/').any(|segment| segment == "..") {
            return true;
        }
    }
    false
}

fn pi_build_git_source(
    repo: String,
    host: &str,
    path: &str,
    ref_: Option<String>,
) -> Option<PiGitSource> {
    if path.starts_with('/') {
        return None;
    }
    let stripped = path.strip_suffix(".git").unwrap_or(path);
    let normalized_path = stripped.trim_start_matches('/');
    if host.is_empty() || normalized_path.is_empty() || normalized_path.split('/').count() < 2 {
        return None;
    }
    if pi_git_install_part_unsafe(host, false) || pi_git_install_part_unsafe(normalized_path, true)
    {
        return None;
    }
    Some(PiGitSource {
        repo,
        host: host.to_string(),
        path: normalized_path.to_string(),
        ref_,
    })
}

fn pi_split_git_ref(url: &str) -> (String, Option<String>) {
    if let Some(rest) = url.strip_prefix("git@") {
        if let Some(colon) = rest.find(':') {
            let host = &rest[..colon];
            let path_with_ref = &rest[colon + 1..];
            if let Some(at) = path_with_ref.find('@') {
                let repo_path = &path_with_ref[..at];
                let ref_ = &path_with_ref[at + 1..];
                if !repo_path.is_empty() && !ref_.is_empty() {
                    return (format!("git@{host}:{repo_path}"), Some(ref_.to_string()));
                }
            }
            return (url.to_string(), None);
        }
    }
    if let Some(scheme_end) = url.find("://") {
        let prefix_end = scheme_end + 3;
        let after_scheme = &url[prefix_end..];
        let Some(slash) = after_scheme.find('/') else {
            return (url.to_string(), None);
        };
        let authority = &after_scheme[..slash];
        let path_and_rest = &after_scheme[slash + 1..];
        let path_end = path_and_rest
            .find(['?', '#'])
            .unwrap_or(path_and_rest.len());
        let pathname = &path_and_rest[..path_end];
        if let Some(at) = pathname.find('@') {
            let repo_path = &pathname[..at];
            let ref_ = &pathname[at + 1..];
            if !repo_path.is_empty() && !ref_.is_empty() {
                let repo = format!("{}://{}/{}", &url[..scheme_end], authority, repo_path);
                return (repo, Some(ref_.to_string()));
            }
        }
        return (url.to_string(), None);
    }
    if let Some(slash) = url.find('/') {
        let host = &url[..slash];
        let path_with_ref = &url[slash + 1..];
        if let Some(at) = path_with_ref.find('@') {
            let repo_path = &path_with_ref[..at];
            let ref_ = &path_with_ref[at + 1..];
            if !repo_path.is_empty() && !ref_.is_empty() {
                return (format!("{host}/{repo_path}"), Some(ref_.to_string()));
            }
        }
    }
    (url.to_string(), None)
}

struct PiHostedGitInfo {
    host: String,
    user: String,
    project: String,
    committish: Option<String>,
}

fn pi_split_hosted_path(path: &str) -> Option<(String, String)> {
    let clean = path.trim_matches('/');
    let clean = clean.strip_suffix(".git").unwrap_or(clean);
    let mut segments = clean.split('/');
    let user = segments.next()?;
    let project: Vec<&str> = segments.filter(|segment| !segment.is_empty()).collect();
    if user.is_empty() || project.is_empty() {
        return None;
    }
    Some((user.to_string(), project.join("/")))
}

fn pi_hosted_git_info(url: &str) -> Option<PiHostedGitInfo> {
    for (prefix, host) in [
        ("github:", "github.com"),
        ("gitlab:", "gitlab.com"),
        ("bitbucket:", "bitbucket.org"),
        ("gist:", "gist.github.com"),
    ] {
        if let Some(rest) = url.strip_prefix(prefix) {
            let (path, fragment) = rest
                .split_once('#')
                .map_or((rest, None), |(path, fragment)| (path, Some(fragment)));
            let (user, project) = pi_split_hosted_path(path)?;
            return Some(PiHostedGitInfo {
                host: host.to_string(),
                user,
                project,
                committish: fragment.filter(|value| !value.is_empty()).map(str::to_string),
            });
        }
    }
    let (base, fragment) = url
        .split_once('#')
        .map_or((url, None), |(base, fragment)| (base, Some(fragment)));
    let (host, path) = if let Some(scheme_end) = base.find("://") {
        let after_scheme = &base[scheme_end + 3..];
        let slash = after_scheme.find('/')?;
        let authority = &after_scheme[..slash];
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let host = authority.split(':').next().unwrap_or(authority);
        (host.to_string(), &after_scheme[slash + 1..])
    } else if let Some(rest) = base.strip_prefix("git@") {
        let colon = rest.find(':')?;
        (rest[..colon].to_string(), &rest[colon + 1..])
    } else {
        return None;
    };
    let lower = host.to_ascii_lowercase();
    let canonical_host = match lower.as_str() {
        "github.com" => "github.com",
        "gitlab.com" => "gitlab.com",
        "bitbucket.org" => "bitbucket.org",
        "gist.github.com" => "gist.github.com",
        _ => return None,
    };
    let (user, project) = pi_split_hosted_path(path)?;
    Some(PiHostedGitInfo {
        host: canonical_host.to_string(),
        user,
        project,
        committish: fragment.filter(|value| !value.is_empty()).map(str::to_string),
    })
}

fn pi_parse_git_url(source: &str) -> Option<PiGitSource> {
    let trimmed = source.trim();
    let has_git_prefix = trimmed.starts_with("git:");
    let url = if has_git_prefix {
        trimmed[4..].trim()
    } else {
        trimmed
    };
    if !has_git_prefix && !(url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("ssh://")
        || url.starts_with("git://"))
    {
        return None;
    }
    let (repo_without_ref, split_ref) = pi_split_git_ref(url);
    if let Some(info) = pi_hosted_git_info(&repo_without_ref) {
        let shorthand = ["github:", "gitlab:", "bitbucket:", "gist:"]
            .iter()
            .any(|prefix| repo_without_ref.starts_with(prefix));
        let use_https = !(repo_without_ref.starts_with("http://")
            || repo_without_ref.starts_with("https://")
            || repo_without_ref.starts_with("ssh://")
            || repo_without_ref.starts_with("git://")
            || repo_without_ref.starts_with("git@"));
        let repo = if shorthand {
            format!("https://{}/{}/{}", info.host, info.user, info.project)
        } else if use_https {
            format!("https://{repo_without_ref}")
        } else {
            repo_without_ref.clone()
        };
        let path = format!("{}/{}", info.user, info.project);
        return pi_build_git_source(repo, &info.host, &path, split_ref.or(info.committish));
    }
    if let Some(rest) = repo_without_ref.strip_prefix("git@") {
        let colon = rest.find(':')?;
        let host = &rest[..colon];
        let path = &rest[colon + 1..];
        return pi_build_git_source(repo_without_ref.clone(), host, path, split_ref);
    }
    if let Some(scheme_end) = repo_without_ref.find("://") {
        let after_scheme = &repo_without_ref[scheme_end + 3..];
        let slash = after_scheme.find('/').unwrap_or(after_scheme.len());
        let authority = &after_scheme[..slash];
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let host = authority.split(':').next().unwrap_or(authority);
        let path_part = if slash < after_scheme.len() {
            &after_scheme[slash + 1..]
        } else {
            ""
        };
        let path = path_part
            .split(['?', '#'])
            .next()
            .unwrap_or(path_part);
        return pi_build_git_source(repo_without_ref.clone(), host, path, split_ref);
    }
    let slash = repo_without_ref.find('/')?;
    let host = &repo_without_ref[..slash];
    if !host.contains('.') && host != "localhost" {
        return None;
    }
    let path = &repo_without_ref[slash + 1..];
    let repo = format!("https://{repo_without_ref}");
    pi_build_git_source(repo, host, path, split_ref)
}

fn pi_parse_package_source(source: &str) -> PiPackageSource {
    if let Some(spec) = source.strip_prefix("npm:") {
        let spec = spec.trim().to_string();
        let (name, version) = pi_parse_npm_spec(&spec);
        let range = version.as_deref().and_then(pi_semver_valid_range);
        return PiPackageSource::Npm(PiNpmSource { spec, name, range });
    }
    if pi_source_is_local(source) {
        return PiPackageSource::Local {
            path: source.to_string(),
        };
    }
    if let Some(git) = pi_parse_git_url(source) {
        return PiPackageSource::Git(git);
    }
    PiPackageSource::Local {
        path: source.to_string(),
    }
}

// ── Minimal semver matching for installed package checks ─────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct PiSemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<String>,
}

fn pi_parse_semver_full(input: &str) -> Option<PiSemVer> {
    let mut text = input.trim();
    if let Some(rest) = text.strip_prefix('v') {
        text = rest;
    }
    let text = text.split('+').next().unwrap_or(text);
    let (core, pre_str) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if pre_str.is_some_and(|pre| pre.is_empty()) {
        return None;
    }
    let pre = pre_str
        .map(|pre| pre.split('.').map(str::to_string).collect())
        .unwrap_or_default();
    Some(PiSemVer {
        major,
        minor,
        patch,
        pre,
    })
}

fn pi_compare_semver(left: &PiSemVer, right: &PiSemVer) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match left
        .major
        .cmp(&right.major)
        .then(left.minor.cmp(&right.minor))
        .then(left.patch.cmp(&right.patch))
    {
        Ordering::Equal => {}
        other => return other,
    }
    match (left.pre.is_empty(), right.pre.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (left_id, right_id) in left.pre.iter().zip(right.pre.iter()) {
                if left_id == right_id {
                    continue;
                }
                let left_num = left_id.chars().all(|ch| ch.is_ascii_digit());
                let right_num = right_id.chars().all(|ch| ch.is_ascii_digit());
                return match (left_num, right_num) {
                    (true, true) => left_id
                        .parse::<u64>()
                        .unwrap_or(0)
                        .cmp(&right_id.parse::<u64>().unwrap_or(0)),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => left_id.cmp(right_id),
                };
            }
            left.pre.len().cmp(&right.pre.len())
        }
    }
}

#[derive(Clone, Debug)]
struct PiPartialVersion {
    major: Option<u64>,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Vec<String>,
}

fn pi_parse_partial_version(input: &str) -> Option<PiPartialVersion> {
    let mut text = input.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix('v') {
        text = rest;
    }
    let text = text.split('+').next().unwrap_or(text);
    let (core, pre_str) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let parse_part = |part: &str| -> Option<Option<u64>> {
        if part == "*" || part.eq_ignore_ascii_case("x") {
            Some(None)
        } else if part.is_empty() {
            None
        } else {
            part.parse::<u64>().ok().map(Some)
        }
    };
    let major = parse_part(parts[0])?;
    let minor = if parts.len() > 1 {
        parse_part(parts[1])?
    } else {
        None
    };
    let patch = if parts.len() > 2 {
        parse_part(parts[2])?
    } else {
        None
    };
    if major.is_none() && (minor.is_some() || patch.is_some()) {
        return None;
    }
    if minor.is_none() && patch.is_some() {
        return None;
    }
    let pre = if pre_str.is_some_and(|pre| pre.is_empty()) {
        return None;
    } else {
        pre_str
            .map(|pre| pre.split('.').map(str::to_string).collect())
            .unwrap_or_default()
    };
    Some(PiPartialVersion {
        major,
        minor,
        patch,
        pre,
    })
}

fn pi_partial_lower(partial: &PiPartialVersion) -> PiSemVer {
    PiSemVer {
        major: partial.major.unwrap_or(0),
        minor: partial.minor.unwrap_or(0),
        patch: partial.patch.unwrap_or(0),
        pre: partial.pre.clone(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiRangeOp {
    Gt,
    Gte,
    Lt,
    Lte,
    Eq,
    Caret,
    Tilde,
    Bare,
}

fn pi_partial_bare_matches(version: &PiSemVer, partial: &PiPartialVersion) -> bool {
    let Some(major) = partial.major else {
        return true;
    };
    if version.major != major {
        return false;
    }
    let Some(minor) = partial.minor else {
        return true;
    };
    if version.minor != minor {
        return false;
    }
    let Some(patch) = partial.patch else {
        return true;
    };
    if version.patch != patch {
        return false;
    }
    version.pre == partial.pre
}

fn pi_comparator_matches(
    version: &PiSemVer,
    op: PiRangeOp,
    partial: &PiPartialVersion,
) -> bool {
    use std::cmp::Ordering;
    let lower = pi_partial_lower(partial);
    match op {
        PiRangeOp::Bare | PiRangeOp::Eq => pi_partial_bare_matches(version, partial),
        PiRangeOp::Gt => {
            if partial.minor.is_none() {
                version.major > lower.major
            } else if partial.patch.is_none() {
                pi_compare_semver(version, &PiSemVer {
                    major: lower.major,
                    minor: lower.minor + 1,
                    patch: 0,
                    pre: Vec::new(),
                }) != Ordering::Less
            } else {
                pi_compare_semver(version, &lower) == Ordering::Greater
            }
        }
        PiRangeOp::Gte => pi_compare_semver(version, &lower) != Ordering::Less,
        PiRangeOp::Lt => pi_compare_semver(version, &lower) == Ordering::Less,
        PiRangeOp::Lte => {
            if partial.minor.is_none() {
                version.major <= lower.major
            } else if partial.patch.is_none() {
                pi_compare_semver(version, &PiSemVer {
                    major: lower.major,
                    minor: lower.minor + 1,
                    patch: 0,
                    pre: Vec::new(),
                }) == Ordering::Less
            } else {
                pi_compare_semver(version, &lower) != Ordering::Greater
            }
        }
        PiRangeOp::Caret => {
            let Some(major) = partial.major else {
                return true;
            };
            let minor = partial.minor.unwrap_or(0);
            let patch = partial.patch.unwrap_or(0);
            if pi_compare_semver(version, &lower) == Ordering::Less {
                return false;
            }
            let upper = if major > 0 {
                PiSemVer {
                    major: major + 1,
                    minor: 0,
                    patch: 0,
                    pre: Vec::new(),
                }
            } else if minor > 0 {
                PiSemVer {
                    major: 0,
                    minor: minor + 1,
                    patch: 0,
                    pre: Vec::new(),
                }
            } else if partial.patch.is_some() {
                PiSemVer {
                    major: 0,
                    minor: 0,
                    patch: patch + 1,
                    pre: Vec::new(),
                }
            } else if partial.minor.is_some() {
                PiSemVer {
                    major: 0,
                    minor: 1,
                    patch: 0,
                    pre: Vec::new(),
                }
            } else {
                PiSemVer {
                    major: 1,
                    minor: 0,
                    patch: 0,
                    pre: Vec::new(),
                }
            };
            pi_compare_semver(version, &upper) == Ordering::Less
        }
        PiRangeOp::Tilde => {
            let Some(major) = partial.major else {
                return true;
            };
            let minor = partial.minor.unwrap_or(0);
            let patch = partial.patch.unwrap_or(0);
            if pi_compare_semver(version, &lower) == Ordering::Less {
                return false;
            }
            let upper = if partial.minor.is_none() {
                PiSemVer {
                    major: major + 1,
                    minor: 0,
                    patch: 0,
                    pre: Vec::new(),
                }
            } else {
                PiSemVer {
                    major,
                    minor: minor + 1,
                    patch: 0,
                    pre: Vec::new(),
                }
            };
            pi_compare_semver(version, &upper) == Ordering::Less
        }
    }
}

fn pi_range_parse(range: &str) -> Option<Vec<Vec<(PiRangeOp, PiPartialVersion)>>> {
    if range.trim().is_empty() {
        return None;
    }
    let mut alternatives = Vec::new();
    for alternative in range.split("||") {
        let alternative = alternative.trim();
        if alternative.is_empty() {
            return None;
        }
        let mut comparators = Vec::new();
        if let Some((left, right)) = alternative.split_once(" - ") {
            let left = pi_parse_partial_version(left.trim())?;
            let right = pi_parse_partial_version(right.trim())?;
            comparators.push((PiRangeOp::Gte, left));
            comparators.push((PiRangeOp::Lte, right));
            alternatives.push(comparators);
            continue;
        }
        for token in alternative.split_whitespace() {
            let (op, rest) = if let Some(rest) = token.strip_prefix(">=") {
                (PiRangeOp::Gte, rest)
            } else if let Some(rest) = token.strip_prefix("<=") {
                (PiRangeOp::Lte, rest)
            } else if let Some(rest) = token.strip_prefix('>') {
                (PiRangeOp::Gt, rest)
            } else if let Some(rest) = token.strip_prefix('<') {
                (PiRangeOp::Lt, rest)
            } else if let Some(rest) = token.strip_prefix('=') {
                (PiRangeOp::Eq, rest)
            } else if let Some(rest) = token.strip_prefix('^') {
                (PiRangeOp::Caret, rest)
            } else if let Some(rest) = token.strip_prefix('~') {
                (PiRangeOp::Tilde, rest)
            } else {
                (PiRangeOp::Bare, token)
            };
            let partial = pi_parse_partial_version(rest)?;
            comparators.push((op, partial));
        }
        if comparators.is_empty() {
            return None;
        }
        alternatives.push(comparators);
    }
    Some(alternatives)
}

fn pi_semver_valid_range(input: &str) -> Option<String> {
    pi_range_parse(input).map(|_| input.trim().to_string())
}

fn pi_semver_satisfies(version: &str, range: &str) -> bool {
    let Some(version) = pi_parse_semver_full(version) else {
        return false;
    };
    let Some(alternatives) = pi_range_parse(range) else {
        return false;
    };
    for comparators in alternatives {
        let prerelease_allowed = version.pre.is_empty()
            || comparators.iter().any(|(_, partial)| {
                partial.major == Some(version.major)
                    && partial.minor == Some(version.minor)
                    && partial.patch == Some(version.patch)
                    && !partial.pre.is_empty()
            });
        if !prerelease_allowed {
            continue;
        }
        if comparators
            .iter()
            .all(|(op, partial)| pi_comparator_matches(&version, *op, partial))
        {
            return true;
        }
    }
    false
}

// ── Settings packages, paths and installation ────────────────────────

fn pi_scoped_base_dir(
    scope: &str,
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Result<PathBuf, String> {
    if scope == "project" {
        if !project_trusted {
            return Err(
                "Project is not trusted; refusing to access project package storage".to_string(),
            );
        }
        return Ok(cwd.join(".pi"));
    }
    Ok(agent_dir.to_path_buf())
}

fn pi_package_identity(
    source: &str,
    scope: &str,
    cwd: &Path,
    agent_dir: &Path,
    home_dir: &Path,
    project_trusted: bool,
) -> Result<Option<String>, PiPathError> {
    match pi_parse_package_source(source) {
        PiPackageSource::Npm(npm) => Ok(Some(format!("npm:{}", npm.name))),
        PiPackageSource::Git(git) => Ok(Some(format!("git:{}/{}", git.host, git.path))),
        PiPackageSource::Local { path } => {
            let Ok(base) = pi_scoped_base_dir(scope, cwd, agent_dir, project_trusted) else {
                return Ok(None);
            };
            let resolved = pi_resolve_path(&path, &base, home_dir, true)?;
            Ok(Some(format!(
                "local:{}",
                pi_lexical_normalize(&absolute_skill_path(&resolved)).to_string_lossy()
            )))
        }
    }
}

fn pi_collect_configured_scope(
    settings: Option<&serde_json::Map<String, Value>>,
    scope: &'static str,
    cwd: &Path,
    agent_dir: &Path,
    home_dir: &Path,
    project_trusted: bool,
) -> Result<Vec<PiConfiguredPackage>, PiPathError> {
    let Some(packages) = settings
        .and_then(|record| record.get("packages"))
        .and_then(Value::as_array)
    else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in packages {
        let (source, filter, autoload_false) = match entry {
            Value::String(source) => (source.clone(), None, false),
            Value::Object(object) => {
                let Some(source) = object.get("source").and_then(Value::as_str) else {
                    continue;
                };
                let autoload_false =
                    object.get("autoload").and_then(Value::as_bool) == Some(false);
                (
                    source.to_string(),
                    Some(Value::Object(object.clone())),
                    autoload_false,
                )
            }
            _ => continue,
        };
        let Some(identity) = pi_package_identity(
            &source,
            scope,
            cwd,
            agent_dir,
            home_dir,
            project_trusted,
        )?
        else {
            continue;
        };
        out.push(PiConfiguredPackage {
            source,
            filter,
            scope,
            identity,
            autoload_false,
        });
    }
    Ok(out)
}

fn pi_configured_packages(
    global_settings: Option<&serde_json::Map<String, Value>>,
    project_settings: Option<&serde_json::Map<String, Value>>,
    cwd: &Path,
    agent_dir: &Path,
    home_dir: &Path,
    project_trusted: bool,
) -> Result<Vec<PiConfiguredPackage>, PiPathError> {
    let mut all = Vec::new();
    if project_trusted {
        all.extend(pi_collect_configured_scope(
            project_settings,
            "project",
            cwd,
            agent_dir,
            home_dir,
            project_trusted,
        )?);
    }
    all.extend(pi_collect_configured_scope(
        global_settings,
        "user",
        cwd,
        agent_dir,
        home_dir,
        project_trusted,
    )?);
    let mut result: Vec<PiConfiguredPackage> = Vec::new();
    for entry in all {
        if let Some(index) = result
            .iter()
            .position(|existing| existing.identity == entry.identity)
        {
            let existing_scope = result[index].scope;
            if existing_scope == "project" && entry.scope == "user" {
                if result[index].autoload_false {
                    result.push(entry);
                }
            } else if entry.scope == "project" {
                result[index] = entry;
            }
            continue;
        }
        result.push(entry);
    }
    Ok(result)
}

fn pi_resolve_npm_command(
    global_settings: Option<&serde_json::Map<String, Value>>,
    project_settings: Option<&serde_json::Map<String, Value>>,
) -> Result<PiNpmCommand, String> {
    let configured = project_settings
        .and_then(|record| record.get("npmCommand"))
        .or_else(|| global_settings.and_then(|record| record.get("npmCommand")));
    let Some(value) = configured else {
        return Ok(PiNpmCommand::default());
    };
    if value.is_null() {
        return Ok(PiNpmCommand::default());
    }
    let Some(entries) = value.as_array() else {
        return Ok(PiNpmCommand::default());
    };
    if entries.is_empty() {
        return Ok(PiNpmCommand::default());
    }
    let mut parts = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(text) = entry.as_str() else {
            return Err("Invalid npmCommand: entries must be strings".to_string());
        };
        parts.push(text.to_string());
    }
    let command = parts.remove(0);
    if command.is_empty() {
        return Err("Invalid npmCommand: first array entry must be a non-empty command".to_string());
    }
    Ok(PiNpmCommand {
        command,
        args: parts,
    })
}

fn pi_normalize_command_name(command: &str) -> String {
    let base = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command);
    let lower = base.to_ascii_lowercase();
    for extension in [".cmd", ".exe"] {
        if lower.ends_with(extension) {
            return base[..base.len() - extension.len()].to_string();
        }
    }
    base.to_string()
}

fn pi_package_manager_name(command: &PiNpmCommand) -> Result<String, String> {
    let supported = ["npm", "pnpm", "bun"];
    let direct = pi_normalize_command_name(&command.command);
    if let Some(separator) = command.args.iter().rposition(|arg| arg == "--") {
        if let Some(wrapped) = command.args.get(separator + 1) {
            return Ok(pi_normalize_command_name(wrapped));
        }
        return Ok(direct);
    }
    if supported.contains(&direct.as_str()) {
        return Ok(direct);
    }
    let mut wrapped = Vec::new();
    for arg in &command.args {
        let name = pi_normalize_command_name(arg);
        if supported.contains(&name.as_str()) && !wrapped.contains(&name) {
            wrapped.push(name);
        }
    }
    if wrapped.len() > 1 {
        return Err(format!(
            "Ambiguous npmCommand package managers: {}",
            wrapped.join(", ")
        ));
    }
    Ok(wrapped.into_iter().next().unwrap_or(direct))
}

fn pi_npm_install_root(
    scope: &str,
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Result<PathBuf, String> {
    Ok(pi_scoped_base_dir(scope, cwd, agent_dir, project_trusted)?.join("npm"))
}

fn pi_git_install_root(
    scope: &str,
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Result<PathBuf, String> {
    Ok(pi_scoped_base_dir(scope, cwd, agent_dir, project_trusted)?.join("git"))
}

fn pi_join_relative_inside(root: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty()
        || relative.contains('\\')
        || relative.contains('\0')
        || relative.starts_with('/')
    {
        return None;
    }
    let normalized_root = pi_lexical_normalize(&absolute_skill_path(root));
    let mut out = normalized_root.clone();
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        out.push(segment);
    }
    if !out.starts_with(&normalized_root) || out == normalized_root {
        return None;
    }
    Some(out)
}

fn pi_npm_package_path(install_root: &Path, name: &str) -> Option<PathBuf> {
    let node_modules = install_root.join("node_modules");
    pi_join_relative_inside(&node_modules, name)
}

fn pi_git_install_path(
    source: &PiGitSource,
    scope: &str,
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Result<Option<PathBuf>, String> {
    let root = pi_git_install_root(scope, cwd, agent_dir, project_trusted)?;
    Ok(pi_join_relative_inside(
        &root,
        &format!("{}/{}", source.host, source.path),
    ))
}

fn pi_cloud_sync_marker_commands(path: &Path) -> Vec<(String, Vec<String>)> {
    let path = path.to_string_lossy().to_string();
    let mut commands = Vec::new();
    #[cfg(target_os = "macos")]
    {
        for marker in ["com.dropbox.ignored", "com.apple.fileprovider.ignore#P"] {
            commands.push((
                "xattr".to_string(),
                vec![
                    "-w".to_string(),
                    marker.to_string(),
                    "1".to_string(),
                    path.clone(),
                ],
            ));
        }
    }
    #[cfg(target_os = "linux")]
    {
        for marker in ["user.com.dropbox.ignored"] {
            commands.push((
                "setfattr".to_string(),
                vec![
                    "-n".to_string(),
                    marker.to_string(),
                    "-v".to_string(),
                    "1".to_string(),
                    path.clone(),
                ],
            ));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = path;
    commands
}

fn pi_mark_path_ignored_by_cloud_sync(path: &Path) {
    for (program, args) in pi_cloud_sync_marker_commands(path) {
        let _ = std::process::Command::new(&program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

fn pi_ensure_npm_project(install_root: &Path) {
    let _ = fs::create_dir_all(install_root);
    pi_mark_path_ignored_by_cloud_sync(install_root);
    let ignore_path = install_root.join(".gitignore");
    if !ignore_path.exists() {
        let _ = fs::write(&ignore_path, "*\n!.gitignore\n");
    }
    let package_json = install_root.join("package.json");
    if !package_json.exists() {
        let _ = fs::write(
            &package_json,
            "{\n  \"name\": \"pi-extensions\",\n  \"private\": true\n}",
        );
    }
}

fn pi_ensure_git_ignore(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    let ignore_path = dir.join(".gitignore");
    if !ignore_path.exists() {
        let _ = fs::write(&ignore_path, "*\n!.gitignore\n");
    }
}

fn pi_npm_install_args(package_manager: &str, specs: &[String], install_root: &Path) -> Vec<String> {
    let root = install_root.to_string_lossy().to_string();
    let mut args = Vec::new();
    match package_manager {
        "bun" => {
            args.push("install".to_string());
            args.extend(specs.iter().cloned());
            args.push("--cwd".to_string());
            args.push(root);
            args.push("--omit=peer".to_string());
        }
        "pnpm" => {
            args.push("install".to_string());
            args.extend(specs.iter().cloned());
            args.push("--prefix".to_string());
            args.push(root);
            args.push("--config.auto-install-peers=false".to_string());
            args.push("--config.strict-peer-dependencies=false".to_string());
            args.push("--config.strict-dep-builds=false".to_string());
        }
        _ => {
            args.push("install".to_string());
            args.extend(specs.iter().cloned());
            args.push("--prefix".to_string());
            args.push(root);
            args.push("--legacy-peer-deps".to_string());
        }
    }
    args
}

fn pi_git_dependency_install_args(package_manager: &str) -> Vec<String> {
    match package_manager {
        "bun" => vec![
            "install".to_string(),
            "--omit=dev".to_string(),
            "--omit=peer".to_string(),
        ],
        "pnpm" => vec![
            "install".to_string(),
            "--prod".to_string(),
            "--config.auto-install-peers=false".to_string(),
            "--config.strict-peer-dependencies=false".to_string(),
            "--config.strict-dep-builds=false".to_string(),
        ],
        "npm" => vec![
            "install".to_string(),
            "--omit=dev".to_string(),
            "--legacy-peer-deps".to_string(),
        ],
        _ => vec!["install".to_string()],
    }
}

fn pi_capture_package_command(
    binary: &str,
    args: &[String],
    cwd: Option<&Path>,
    environment: &[(String, String)],
    timeout: std::time::Duration,
) -> Result<String, String> {
    let mut command =
        crate::acp_runner::provider_process_command_in_environment(binary, environment, cwd);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let result = crate::process_command::run_command_capture_with_timeout(
        command,
        timeout,
        None,
        crate::process_command::CliCommandOptions::default(),
    )
    .map_err(|error| error.message().to_string())?;
    if result.timed_out {
        return Err(format!(
            "{binary} {} timed out after {}ms",
            args.join(" "),
            timeout.as_millis()
        ));
    }
    if result.code != 0 {
        let detail = if !result.stderr.trim().is_empty() {
            result.stderr.trim()
        } else {
            result.stdout.trim()
        };
        return Err(format!(
            "{binary} {} failed with code {}: {detail}",
            args.join(" "),
            result.code
        ));
    }
    Ok(result.stdout.trim().to_string())
}

fn pi_run_package_command(
    binary: &str,
    args: &[String],
    cwd: Option<&Path>,
    environment: &[(String, String)],
    timeout: std::time::Duration,
) -> Result<(), String> {
    pi_capture_package_command(binary, args, cwd, environment, timeout).map(|_| ())
}

fn pi_run_npm_command(
    npm_command: &PiNpmCommand,
    extra_args: &[String],
    cwd: Option<&Path>,
    environment: &[(String, String)],
) -> Result<(), String> {
    let mut args = npm_command.args.clone();
    args.extend(extra_args.iter().cloned());
    pi_run_package_command(
        &npm_command.command,
        &args,
        cwd,
        environment,
        PI_PACKAGE_COMMAND_TIMEOUT,
    )
}

#[derive(Default)]
struct PiGlobalNpmRootCache {
    command_key: Option<String>,
    resolved: bool,
    root: Option<PathBuf>,
}

impl PiGlobalNpmRootCache {
    fn resolve(
        &mut self,
        npm_command: &PiNpmCommand,
        environment: &[(String, String)],
    ) -> Option<PathBuf> {
        let mut key = npm_command.command.clone();
        for arg in &npm_command.args {
            key.push('\0');
            key.push_str(arg);
        }
        if self.resolved && self.command_key.as_deref() == Some(key.as_str()) {
            return self.root.clone();
        }
        let root = pi_npm_global_root(npm_command, environment);
        self.command_key = Some(key);
        self.resolved = true;
        self.root = root.clone();
        root
    }
}

fn pi_npm_global_root(
    npm_command: &PiNpmCommand,
    environment: &[(String, String)],
) -> Option<PathBuf> {
    let package_manager = pi_package_manager_name(npm_command).ok()?;
    let mut args = npm_command.args.clone();
    if package_manager == "bun" {
        args.push("pm".to_string());
        args.push("bin".to_string());
        args.push("-g".to_string());
        let stdout = pi_capture_package_command(
            &npm_command.command,
            &args,
            None,
            environment,
            PI_PACKAGE_COMMAND_TIMEOUT,
        )
        .ok()?;
        if stdout.is_empty() {
            return None;
        }
        let bin_dir = PathBuf::from(stdout);
        let base = bin_dir.parent()?.to_path_buf();
        return Some(base.join("install").join("global").join("node_modules"));
    }
    args.push("root".to_string());
    args.push("-g".to_string());
    let stdout = pi_capture_package_command(
        &npm_command.command,
        &args,
        None,
        environment,
        PI_PACKAGE_COMMAND_TIMEOUT,
    )
    .ok()?;
    if stdout.is_empty() {
        return None;
    }
    Some(PathBuf::from(stdout))
}

fn pi_pnpm_global_package_path(
    npm_command: &PiNpmCommand,
    environment: &[(String, String)],
    package_name: &str,
) -> Option<PathBuf> {
    if pi_package_manager_name(npm_command).ok()? != "pnpm" {
        return None;
    }
    let mut args = npm_command.args.clone();
    for arg in ["list", "-g", "--depth", "0", "--json"] {
        args.push(arg.to_string());
    }
    let stdout = pi_capture_package_command(
        &npm_command.command,
        &args,
        None,
        environment,
        PI_PACKAGE_COMMAND_TIMEOUT,
    )
    .ok()?;
    let value: Value = serde_json::from_str(&stdout).ok()?;
    for entry in value.as_array()? {
        if let Some(path) = entry
            .get("dependencies")
            .and_then(|dependencies| dependencies.get(package_name))
            .and_then(|dependency| dependency.get("path"))
            .and_then(Value::as_str)
        {
            return Some(PathBuf::from(path));
        }
    }
    None
}

fn pi_legacy_global_npm_install_path(
    source: &PiNpmSource,
    npm_command: &PiNpmCommand,
    environment: &[(String, String)],
    global_root: &mut PiGlobalNpmRootCache,
) -> Option<PathBuf> {
    if let Some(path) = pi_pnpm_global_package_path(npm_command, environment, &source.name) {
        return Some(path);
    }
    let root = global_root.resolve(npm_command, environment)?;
    pi_join_relative_inside(&root, &source.name)
}

fn pi_npm_resolve_install_path(
    source: &PiNpmSource,
    scope: &str,
    managed_path: PathBuf,
    npm_command: &PiNpmCommand,
    environment: &[(String, String)],
    global_root: &mut PiGlobalNpmRootCache,
) -> PathBuf {
    if scope != "user" || managed_path.exists() {
        return managed_path;
    }
    match pi_legacy_global_npm_install_path(source, npm_command, environment, global_root) {
        Some(legacy) if legacy.exists() => legacy,
        _ => managed_path,
    }
}

fn pi_git_command_environment(environment: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = environment.to_vec();
    if pi_environment_raw_value(&out, "GIT_TERMINAL_PROMPT").is_none() {
        out.push(("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()));
    }
    out
}

fn pi_run_git_command(
    args: &[String],
    cwd: Option<&Path>,
    environment: &[(String, String)],
) -> Result<(), String> {
    let env = pi_git_command_environment(environment);
    pi_run_package_command("git", args, cwd, &env, PI_PACKAGE_COMMAND_TIMEOUT)
}

fn pi_installed_npm_version(install_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(install_path.join("package.json")).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: Value = serde_json::from_str(raw).ok()?;
    value
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn pi_installed_npm_matches_configured(source: &PiNpmSource, install_path: &Path) -> bool {
    let Some(installed) = pi_installed_npm_version(install_path) else {
        return false;
    };
    match &source.range {
        Some(range) => pi_semver_satisfies(&installed, range),
        None => true,
    }
}

fn pi_prune_empty_git_parents(target: &Path, root: &Path) {
    let normalized_root = pi_lexical_normalize(&absolute_skill_path(root));
    let mut current = target.parent().map(Path::to_path_buf);
    while let Some(dir) = current {
        let normalized = pi_lexical_normalize(&absolute_skill_path(&dir));
        if normalized == normalized_root || !normalized.starts_with(&normalized_root) {
            break;
        }
        let empty = fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if !empty || fs::remove_dir(&dir).is_err() {
            break;
        }
        current = dir.parent().map(Path::to_path_buf);
    }
}

fn pi_install_git_package(
    source: &PiGitSource,
    target: &Path,
    scope: &str,
    cwd: &Path,
    agent_dir: &Path,
    project_trusted: bool,
    environment: &[(String, String)],
    npm_command: &PiNpmCommand,
) -> Result<(), String> {
    let git_root = pi_git_install_root(scope, cwd, agent_dir, project_trusted)?;
    pi_ensure_git_ignore(&git_root);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let result = (|| -> Result<(), String> {
        pi_run_git_command(
            &[
                "clone".to_string(),
                source.repo.clone(),
                target.to_string_lossy().to_string(),
            ],
            None,
            environment,
        )?;
        if let Some(ref_) = &source.ref_ {
            pi_run_git_command(
                &["checkout".to_string(), ref_.clone()],
                Some(target),
                environment,
            )?;
        }
        if target.join("package.json").exists() {
            let package_manager = pi_package_manager_name(npm_command)?;
            let args = pi_git_dependency_install_args(&package_manager);
            pi_run_npm_command(npm_command, &args, Some(target), environment)?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(target);
        pi_prune_empty_git_parents(target, &git_root);
        return Err(error);
    }
    Ok(())
}

// ── Package skill resource collection ────────────────────────────────

fn pi_read_pi_manifest(package_root: &Path) -> Option<serde_json::Map<String, Value>> {
    let raw = fs::read_to_string(package_root.join("package.json")).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let package: Value = serde_json::from_str(raw).ok()?;
    let pi = package.as_object()?.get("pi")?.as_object()?;
    let mut manifest = serde_json::Map::new();
    for field in ["extensions", "skills", "prompts", "themes"] {
        let Some(entries) = pi.get(field).and_then(Value::as_array) else {
            continue;
        };
        if entries.iter().all(Value::is_string) {
            manifest.insert(field.to_string(), Value::Array(entries.clone()));
        }
    }
    Some(manifest)
}

fn pi_manifest_entries(value: &Value) -> Option<Vec<String>> {
    value.as_array().map(|entries| {
        entries
            .iter()
            .filter_map(|entry| entry.as_str().map(str::to_string))
            .collect()
    })
}

fn pi_package_is_override_pattern(entry: &str) -> bool {
    entry.starts_with('!') || entry.starts_with('+') || entry.starts_with('-')
}

fn pi_package_has_glob(entry: &str) -> bool {
    entry.contains('*') || entry.contains('?')
}

fn pi_package_path_inside(root: &Path, path: &Path) -> bool {
    let normalized_root = pi_lexical_normalize(&absolute_skill_path(root));
    let normalized_path = pi_lexical_normalize(&absolute_skill_path(path));
    if !normalized_path.starts_with(&normalized_root) {
        return false;
    }
    match (fs::canonicalize(&normalized_root), fs::canonicalize(&normalized_path)) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        _ => true,
    }
}

fn pi_collect_glob_candidates(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let full = dir.join(&name);
        let Ok(metadata) = fs::metadata(&full) else {
            continue;
        };
        out.push(full.clone());
        if metadata.is_dir() {
            pi_collect_glob_candidates(&full, out);
        }
    }
}

fn pi_expand_package_glob(pattern: &str, root: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    pi_collect_glob_candidates(root, &mut candidates);
    let mut matches: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|path| {
            if !pi_package_path_inside(root, path) {
                return false;
            }
            let relative = pi_relative_posix(root, path);
            pi_minimatch(&relative, pattern)
        })
        .collect();
    matches.sort_by(|left, right| pi_to_posix(left).cmp(&pi_to_posix(right)));
    matches
}

fn pi_collect_package_files_from_paths(
    paths: &[PathBuf],
    resource_type: PiResourceType,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for path in paths {
        let Ok(metadata) = fs::metadata(path) else {
            continue;
        };
        if metadata.is_file() {
            files.push(path.clone());
        } else if metadata.is_dir() {
            files.extend(collect_pi_resource_files(path, resource_type));
        }
    }
    files
}

fn pi_collect_files_from_manifest_entries(
    entries: &[String],
    root: &Path,
    resource_type: PiResourceType,
) -> Vec<PathBuf> {
    let mut resolved = Vec::new();
    for entry in entries {
        if pi_package_is_override_pattern(entry) {
            continue;
        }
        if pi_package_has_glob(entry) {
            resolved.extend(pi_expand_package_glob(entry, root));
        } else {
            let candidate = Path::new(entry);
            let joined = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                root.join(candidate)
            };
            let normalized = pi_lexical_normalize(&joined);
            if pi_package_path_inside(root, &normalized) {
                resolved.push(normalized);
            }
        }
    }
    pi_collect_package_files_from_paths(&resolved, resource_type)
}

fn pi_manifest_enabled_files(
    entries: &[String],
    root: &Path,
    home_dir: &Path,
    resource_type: PiResourceType,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    let all_files = pi_collect_files_from_manifest_entries(entries, root, resource_type);
    let patterns: Vec<String> = entries
        .iter()
        .filter(|entry| pi_package_is_override_pattern(entry))
        .cloned()
        .collect();
    let enabled = pi_apply_patterns(&all_files, &patterns, root, home_dir)?;
    Ok(all_files
        .into_iter()
        .filter(|file| enabled.contains(file))
        .map(|file| (file, true))
        .collect())
}

fn pi_collect_manifest_files(
    package_root: &Path,
    resource_type: PiResourceType,
    home_dir: &Path,
) -> Result<Vec<PathBuf>, PiPathError> {
    let manifest = pi_read_pi_manifest(package_root);
    let entries = manifest
        .as_ref()
        .and_then(|manifest| manifest.get(resource_type.key()))
        .and_then(pi_manifest_entries);
    if let Some(entries) = entries.filter(|entries| !entries.is_empty()) {
        return Ok(pi_manifest_enabled_files(
            &entries,
            package_root,
            home_dir,
            resource_type,
        )?
        .into_iter()
        .map(|(file, _)| file)
        .collect());
    }
    let dir = package_root.join(resource_type.key());
    if !dir.exists() {
        return Ok(Vec::new());
    }
    Ok(collect_pi_resource_files(&dir, resource_type))
}

fn pi_package_default_files(
    package_root: &Path,
    resource_type: PiResourceType,
    home_dir: &Path,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    let manifest = pi_read_pi_manifest(package_root);
    if let Some(entries) = manifest
        .as_ref()
        .and_then(|manifest| manifest.get(resource_type.key()))
        .and_then(pi_manifest_entries)
    {
        return pi_manifest_enabled_files(&entries, package_root, home_dir, resource_type);
    }
    let dir = package_root.join(resource_type.key());
    if !dir.exists() {
        return Ok(Vec::new());
    }
    Ok(collect_pi_resource_files(&dir, resource_type)
        .into_iter()
        .map(|file| (file, true))
        .collect())
}

fn pi_package_filter_files(
    package_root: &Path,
    user_patterns: &[String],
    resource_type: PiResourceType,
    home_dir: &Path,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    let all_files = pi_collect_manifest_files(package_root, resource_type, home_dir)?;
    if user_patterns.is_empty() {
        return Ok(all_files
            .into_iter()
            .map(|file| (file, false))
            .collect());
    }
    let enabled = pi_apply_patterns(&all_files, user_patterns, package_root, home_dir)?;
    Ok(all_files
        .into_iter()
        .map(|file| {
            let is_enabled = enabled.contains(&file);
            (file, is_enabled)
        })
        .collect())
}

fn pi_apply_autoload_disabled_patterns(
    all_files: &[PathBuf],
    patterns: &[String],
    base_dir: &Path,
    home_dir: &Path,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    let mut result: Vec<(PathBuf, bool)> = Vec::new();
    for pattern in patterns {
        let (target, enabled, exact) = if let Some(rest) = pattern.strip_prefix('+') {
            (rest, true, true)
        } else if let Some(rest) = pattern.strip_prefix('-') {
            (rest, false, true)
        } else if let Some(rest) = pattern.strip_prefix('!') {
            (rest, false, false)
        } else {
            (pattern.as_str(), true, false)
        };
        for file in all_files {
            let matched = if exact {
                pi_matches_any_exact_pattern(
                    file,
                    &[target.to_string()],
                    base_dir,
                    home_dir,
                )?
            } else {
                pi_matches_any_pattern(file, &[target.to_string()], base_dir, home_dir)?
            };
            if !matched {
                continue;
            }
            if let Some(existing) = result.iter_mut().find(|(path, _)| path == file) {
                existing.1 = enabled;
            } else {
                result.push((file.clone(), enabled));
            }
        }
    }
    Ok(result)
}

fn pi_package_delta_files(
    package_root: &Path,
    user_patterns: &[String],
    resource_type: PiResourceType,
    home_dir: &Path,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    if user_patterns.is_empty() {
        return Ok(Vec::new());
    }
    let all_files = pi_collect_manifest_files(package_root, resource_type, home_dir)?;
    pi_apply_autoload_disabled_patterns(&all_files, user_patterns, package_root, home_dir)
}

fn pi_collect_package_resources(
    package_root: &Path,
    filter: Option<&Value>,
    resource_type: PiResourceType,
    home_dir: &Path,
) -> Result<Vec<(PathBuf, bool)>, PiPathError> {
    if let Some(filter) = filter {
        let autoload_false = filter.get("autoload").and_then(Value::as_bool) == Some(false);
        let patterns = filter
            .get(resource_type.key())
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| entry.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            });
        if autoload_false {
            pi_package_delta_files(
                package_root,
                patterns.as_deref().unwrap_or(&[]),
                resource_type,
                home_dir,
            )
        } else if let Some(patterns) = patterns {
            pi_package_filter_files(package_root, &patterns, resource_type, home_dir)
        } else {
            pi_package_default_files(package_root, resource_type, home_dir)
        }
    } else {
        let manifest = pi_read_pi_manifest(package_root);
        if let Some(manifest) = manifest {
            match manifest
                .get(resource_type.key())
                .and_then(pi_manifest_entries)
            {
                Some(entries) => {
                    pi_manifest_enabled_files(&entries, package_root, home_dir, resource_type)
                }
                None => Ok(Vec::new()),
            }
        } else {
            let dir = package_root.join(resource_type.key());
            if dir.exists() {
                Ok(collect_pi_resource_files(&dir, resource_type)
                    .into_iter()
                    .map(|file| (file, true))
                    .collect())
            } else {
                Ok(Vec::new())
            }
        }
    }
}

fn pi_collect_package_skill_resources(
    package_root: &Path,
    filter: Option<&Value>,
    source_label: &str,
    home_dir: &Path,
    accumulator: &mut PiSkillAccumulator,
) -> Result<(), PiPathError> {
    for resource_type in PiResourceType::ALL {
        let entries =
            pi_collect_package_resources(package_root, filter, resource_type, home_dir)?;
        if resource_type == PiResourceType::Skills {
            for (file, enabled) in entries {
                accumulator.add(
                    file,
                    source_label.to_string(),
                    PI_PACKAGE_RESOURCE_RANK,
                    enabled,
                );
            }
        }
    }
    Ok(())
}

fn pi_package_skill_resources(
    cwd: &Path,
    home_dir: &Path,
    agent_dir: &Path,
    project_trusted: bool,
    global_settings: Option<&serde_json::Map<String, Value>>,
    project_settings: Option<&serde_json::Map<String, Value>>,
    environment: &[(String, String)],
    accumulator: &mut PiSkillAccumulator,
) -> Result<(), String> {
    let packages = pi_configured_packages(
        global_settings,
        project_settings,
        cwd,
        agent_dir,
        home_dir,
        project_trusted,
    )?;
    if packages.is_empty() {
        return Ok(());
    }
    let npm_command = pi_resolve_npm_command(global_settings, project_settings)?;
    let offline = pi_package_offline_enabled(environment);
    let mut global_npm_root = PiGlobalNpmRootCache::default();
    for entry in &packages {
        let mut resolved_source = entry.source.clone();
        let mut resolved_scope = entry.scope;
        if entry.scope == "project" && entry.autoload_false {
            if let Some(user) = packages
                .iter()
                .find(|candidate| candidate.scope == "user" && candidate.identity == entry.identity)
            {
                resolved_source = user.source.clone();
                resolved_scope = user.scope;
            }
        }
        match pi_parse_package_source(&resolved_source) {
            PiPackageSource::Local { path } => {
                let base = pi_scoped_base_dir(
                    resolved_scope,
                    cwd,
                    agent_dir,
                    project_trusted,
                )?;
                let resolved = pi_resolve_path(&path, &base, home_dir, true)?;
                let Ok(metadata) = fs::metadata(&resolved) else {
                    continue;
                };
                if !metadata.is_dir() {
                    continue;
                }
                pi_collect_package_skill_resources(
                    &resolved,
                    entry.filter.as_ref(),
                    &entry.source,
                    home_dir,
                    accumulator,
                )?;
            }
            PiPackageSource::Npm(source) => {
                let install_root = pi_npm_install_root(
                    resolved_scope,
                    cwd,
                    agent_dir,
                    project_trusted,
                )?;
                let Some(managed_path) = pi_npm_package_path(&install_root, &source.name) else {
                    continue;
                };
                let mut install_path = pi_npm_resolve_install_path(
                    &source,
                    resolved_scope,
                    managed_path.clone(),
                    &npm_command,
                    environment,
                    &mut global_npm_root,
                );
                let needs_install = !install_path.exists()
                    || !pi_installed_npm_matches_configured(&source, &install_path);
                if needs_install {
                    if offline {
                        continue;
                    }
                    pi_ensure_npm_project(&install_root);
                    let package_manager = pi_package_manager_name(&npm_command)?;
                    let args = pi_npm_install_args(
                        &package_manager,
                        &[source.spec.clone()],
                        &install_root,
                    );
                    pi_run_npm_command(&npm_command, &args, None, environment)?;
                    install_path = pi_npm_resolve_install_path(
                        &source,
                        resolved_scope,
                        managed_path,
                        &npm_command,
                        environment,
                        &mut global_npm_root,
                    );
                    if !install_path.exists() {
                        continue;
                    }
                }
                pi_collect_package_skill_resources(
                    &install_path,
                    entry.filter.as_ref(),
                    &entry.source,
                    home_dir,
                    accumulator,
                )?;
            }
            PiPackageSource::Git(source) => {
                let Some(install_path) = pi_git_install_path(
                    &source,
                    resolved_scope,
                    cwd,
                    agent_dir,
                    project_trusted,
                )?
                else {
                    continue;
                };
                if !install_path.exists() {
                    if offline {
                        continue;
                    }
                    pi_install_git_package(
                        &source,
                        &install_path,
                        resolved_scope,
                        cwd,
                        agent_dir,
                        project_trusted,
                        environment,
                        &npm_command,
                    )?;
                    if !install_path.exists() {
                        continue;
                    }
                }
                pi_collect_package_skill_resources(
                    &install_path,
                    entry.filter.as_ref(),
                    &entry.source,
                    home_dir,
                    accumulator,
                )?;
            }
        }
    }
    Ok(())
}

// ── Origin tables ────────────────────────────────────────────────────

const HOME_ORIGIN_ORDER: &[&str] = &[
    "synara", "codex", "claude", "cursor", "grok", "factory", "opencode", "pi", "devin", "omp",
    "agents",
];

fn home_roots_for_origin(
    origin: &str,
    home: &Path,
    claude_config_dir: &Path,
    synara_base: &Path,
    agent_dir: Option<&str>,
) -> Vec<PathBuf> {
    match origin {
        "synara" => vec![synara_base.join("skills")],
        "codex" => vec![home.join(".codex/skills")],
        "claude" => vec![claude_config_dir.join("skills")],
        "cursor" => vec![
            home.join(".cursor/skills-cursor"),
            home.join(".cursor/skills"),
        ],
        "grok" => vec![home.join(".grok/skills")],
        "factory" => vec![home.join(".factory/skills")],
        "opencode" => vec![home.join(".config/opencode/skills")],
        "pi" => vec![
            agent_dir
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".pi/agent"))
                .join("skills"),
        ],
        "devin" => vec![
            home.join(".config/devin/skills"),
            home.join(".config/cognition/skills"),
            home.join(".codeium/windsurf/skills"),
            home.join(".codeium/windsurf-next/skills"),
            home.join(".codeium/windsurf-insiders/skills"),
            home.join(".devin/skills"),
        ],
        "omp" => vec![
            agent_dir
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".omp/agent"))
                .join("skills"),
        ],
        "agents" => vec![home.join(".agents/skills")],
        _ => Vec::new(),
    }
}

fn project_root_names(origin: &str) -> &'static [&'static str] {
    match origin {
        "synara" => &[".synara"],
        "codex" => &[".codex"],
        "claude" => &[".claude"],
        "cursor" => &[".cursor"],
        "grok" => &[".grok"],
        "factory" => &[".factory"],
        "opencode" => &[".opencode"],
        "pi" => &[".pi"],
        "devin" => &[".devin", ".cognition", ".windsurf"],
        "omp" => &[".omp"],
        "agents" => &[".agents"],
        _ => &[],
    }
}

fn preferred_origins(provider: &str) -> &'static [&'static str] {
    match provider {
        "codex" => &["codex", "agents"],
        "claudeAgent" => &["claude"],
        "cursor" => &["cursor", "agents", "claude", "codex"],
        "antigravity" => &["agents"],
        "grok" => &["grok", "claude", "agents"],
        "droid" => &["factory", "agents", "claude", "codex"],
        "opencode" => &["opencode", "claude", "agents"],
        "pi" => &["pi", "agents"],
        "devin" => &["devin", "claude", "agents"],
        "omp" => &["omp", "agents"],
        _ => &[],
    }
}

fn ordered_origins(
    provider: Option<&str>,
    include_synara: bool,
    include_remaining: bool,
) -> Vec<&'static str> {
    let mut ordered: Vec<&'static str> = provider.map(preferred_origins).unwrap_or(&[]).to_vec();
    if include_synara && !ordered.contains(&"synara") {
        ordered.push("synara");
    }
    if !include_remaining {
        return ordered;
    }
    for origin in HOME_ORIGIN_ORDER {
        if !include_synara && *origin == "synara" {
            continue;
        }
        if !ordered.contains(origin) {
            ordered.push(origin);
        }
    }
    ordered
}

struct CatalogInput {
    cwd: Option<String>,
    provider: Option<String>,
    agent_dir: Option<String>,
    home: PathBuf,
    claude_config_dir: PathBuf,
}

fn roots_for(input: &CatalogInput, ordered: &[&'static str], synara_base: &Path) -> Vec<SkillRoot> {
    let home = input.home.clone();
    let mut home_roots: Vec<SkillRoot> = Vec::new();
    for origin in ordered {
        for path in home_roots_for_origin(
            origin,
            &home,
            &input.claude_config_dir,
            synara_base,
            input.agent_dir.as_deref(),
        ) {
            home_roots.push(SkillRoot {
                path,
                scope: *origin,
                include_md: *origin == "pi" || *origin == "omp",
                follow_symlinks: true,
                namespace: None,
            });
        }
    }
    let home_paths: HashSet<PathBuf> = home_roots
        .iter()
        .filter_map(|r| canon(&r.path).or_else(|| Some(r.path.clone())))
        .collect();

    let mut project_roots: Vec<SkillRoot> = Vec::new();
    if let Some(cwd) = input.cwd.as_ref().filter(|c| !c.trim().is_empty()) {
        for ancestor in ancestors(cwd.trim()) {
            let mut seen_names = HashSet::new();
            for origin in ordered {
                for root_name in project_root_names(origin) {
                    if !seen_names.insert(root_name) {
                        continue;
                    }
                    let root_path = ancestor.join(root_name).join("skills");
                    let resolved = canon(&root_path).unwrap_or_else(|| root_path.clone());
                    if home_paths.contains(&resolved) {
                        continue;
                    }
                    project_roots.push(SkillRoot {
                        path: root_path,
                        scope: "project",
                        include_md: *origin == "pi" || *origin == "omp",
                        follow_symlinks: true,
                        namespace: None,
                    });
                }
            }
        }
    }
    project_roots.extend(home_roots);
    project_roots
}

// ── Claude plugin skill roots ────────────────────────────────────────

fn scope_precedence(scope: &str) -> i32 {
    match scope {
        "managed" => 0,
        "local" => 1,
        "project" => 2,
        "user" => 3,
        _ => 4,
    }
}

fn path_within(parent: &Path, child: &Path) -> bool {
    child == parent || child.starts_with(parent)
}

fn claude_plugin_roots(input: &CatalogInput) -> Vec<SkillRoot> {
    let plugins_dir = input.claude_config_dir.join("plugins");
    let manifest_raw = match fs::read_to_string(plugins_dir.join("installed_plugins.json")) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let cache_root = match canon(&plugins_dir.join("cache")) {
        Some(p) => p,
        None => return Vec::new(),
    };
    let manifest: Value = match serde_json::from_str(&manifest_raw) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let Some(plugins) = manifest.get("plugins").and_then(|p| p.as_object()) else {
        return Vec::new();
    };

    let mut entries: Vec<(String, Vec<(i32, String, String)>)> = Vec::new();
    for (plugin_id, installs) in plugins {
        let id = plugin_id.trim().to_string();
        if id.is_empty() || !id.contains('@') {
            continue;
        }
        let mut parsed: Vec<(i32, String, String)> = Vec::new();
        if let Some(arr) = installs.as_array() {
            for inst in arr {
                let install_path = inst.get("installPath").and_then(|v| v.as_str());
                let scope = inst.get("scope").and_then(|v| v.as_str());
                let project_path = inst.get("projectPath").and_then(|v| v.as_str());
                let (Some(install_path), Some(scope)) = (install_path, scope) else {
                    continue;
                };
                if install_path.trim().is_empty() || !Path::new(install_path).is_absolute() {
                    continue;
                }
                if !matches!(scope, "user" | "project" | "local" | "managed") {
                    continue;
                }
                parsed.push((
                    scope_precedence(scope),
                    scope.to_string(),
                    format!("{}\u{0}{}", project_path.unwrap_or(""), install_path),
                ));
            }
        }
        parsed.sort();
        entries.push((id, parsed));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let cwd = input.cwd.as_ref().map(|c| c.trim().to_string());
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut selected_ids = HashSet::new();
    for (plugin_id, installs) in entries {
        for (_prec, scope, key) in &installs {
            if selected_ids.contains(&plugin_id) {
                break;
            }
            let mut parts = key.split('\u{0}');
            let project_path = parts.next().unwrap_or("");
            let install_path = parts.next().unwrap_or("");
            let applies = if scope == "user" || scope == "managed" {
                true
            } else {
                match (&cwd, project_path.is_empty()) {
                    (Some(cwd), false) => {
                        match (canon(Path::new(project_path)), canon(Path::new(cwd))) {
                            (Some(pp), Some(c)) => path_within(&pp, &c),
                            _ => false,
                        }
                    }
                    _ => false,
                }
            };
            if !applies {
                continue;
            }
            selected_ids.insert(plugin_id.clone());
            let Some(canonical_install) = canon(Path::new(install_path)) else {
                break;
            };
            if !path_within(&cache_root, &canonical_install) {
                break;
            }
            let Some(skills_path) = canon(&canonical_install.join("skills")) else {
                break;
            };
            if !path_within(&canonical_install, &skills_path) || !skills_path.is_dir() {
                break;
            }
            let namespace = plugin_id
                .split('@')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if seen.insert(format!("{plugin_id}\u{0}{}", canonical_install.display())) {
                roots.push(SkillRoot {
                    path: skills_path,
                    scope: "claude",
                    include_md: false,
                    follow_symlinks: false,
                    namespace,
                });
            }
            break;
        }
    }
    roots
}

// ── Scanning ─────────────────────────────────────────────────────────

fn descriptors_from_roots(roots: &[SkillRoot]) -> Vec<Value> {
    let mut out = Vec::new();
    for root in roots {
        for path in collect_skill_paths(&root.path, 0, root.include_md, root.follow_symlinks) {
            if let Some(d) = read_skill_descriptor(&path, root.scope, root.namespace.as_deref()) {
                out.push(d);
            }
        }
    }
    out
}

fn skill_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn dedupe(skills: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for skill in skills {
        let key = skill
            .get("name")
            .and_then(|n| n.as_str())
            .map(skill_name_key)
            .unwrap_or_default();
        if seen.insert(key) {
            out.push(skill);
        }
    }
    out
}

fn disabled_names_from(settings: &Value) -> HashSet<String> {
    settings
        .pointer("/skills/disabled")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(skill_name_key))
                .collect()
        })
        .unwrap_or_default()
}

// ── Handlers ─────────────────────────────────────────────────────────

fn catalog_input_with_home(payload: &Value, home: PathBuf) -> CatalogInput {
    CatalogInput {
        cwd: payload
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        provider: payload
            .get("provider")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        agent_dir: payload
            .get("agentDir")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        claude_config_dir: home.join(".claude"),
        home,
    }
}

#[allow(dead_code)]
fn catalog_input(payload: &Value) -> CatalogInput {
    catalog_input_with_home(payload, home_dir())
}

fn list_skills_catalog(payload: &Value) -> Result<Value, WsErr> {
    let home = home_dir();
    // Upstream `ProviderSkillsCatalogInput` accepts only `cwd`; provider and
    // agentDir are not part of this discovery surface.
    let input = CatalogInput {
        cwd: payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_string),
        provider: None,
        agent_dir: None,
        claude_config_dir: home.join(".claude"),
        home,
    };
    let synara_dir = synara_skills_dir();
    let _ = fs::create_dir_all(&synara_dir);
    let ordered = ordered_origins(None, true, true);
    let mut roots = roots_for(&input, &ordered, &base_dir());
    roots.extend(claude_plugin_roots(&input));
    // includeDuplicateOrigins: every origin copy is returned.
    let skills = descriptors_from_roots(&roots);
    Ok(json!({
        "skills": skills,
        "synaraSkillsDir": synara_dir.to_string_lossy(),
    }))
}

fn required_skills_cwd(payload: &Value) -> Result<String, WsErr> {
    // Upstream `ProviderListSkillsInput.cwd` is a required trimmed non-empty string.
    payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_string)
        .ok_or_else(|| err("cwd is required"))
}

fn resolved_discovery_instance(
    settings: &Value,
    payload: &Value,
) -> Result<crate::provider_instances::ResolvedInstance, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .ok_or_else(|| err("provider is required"))?;
    let instance_id = payload
        .get("instanceId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    crate::provider_instances::resolve_discovery_instance(settings, provider, instance_id)
        .map_err(err)
}

fn list_skills_with_context(
    payload: &Value,
    settings: &Value,
    home: &Path,
    synara_base: &Path,
    state_dir: &Path,
) -> Result<Value, WsErr> {
    if payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .is_none()
    {
        return Err(err("provider is required"));
    }
    let cwd = required_skills_cwd(payload)?;
    let instance = resolved_discovery_instance(settings, payload)?;
    if !instance.enabled {
        return Ok(json!({
            "skills": [],
            "source": "disabled",
            "cached": false,
        }));
    }
    let provider = instance.driver.clone();
    let payload_instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut input = catalog_input_with_home(payload, home.to_path_buf());
    input.cwd = Some(cwd.clone());
    input.provider = Some(provider.clone());
    let _ = fs::create_dir_all(synara_base.join("skills"));
    let ordered = ordered_origins(Some(provider.as_str()), true, true);
    let mut roots = roots_for(&input, &ordered, synara_base);
    roots.extend(claude_plugin_roots(&input));
    let catalog = dedupe(descriptors_from_roots(&roots));
    let mut native = Vec::new();
    let mut native_source = None;
    let mut native_cached = false;
    if provider == "codex" {
        match crate::codex_runner::discover_skills(
            &cwd,
            payload_instance_id.as_deref(),
            payload.get("threadId").and_then(|v| v.as_str()),
            payload
                .get("forceReload")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        ) {
            Ok(value) => {
                native = value
                    .get("skills")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                native_source = value
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                native_cached = value
                    .get("cached")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            Err(error) => {
                eprintln!(
                    "provider-native skill discovery failed; serving the Synara skills catalog only: {}",
                    error.0
                );
            }
        }
    } else if provider == "pi" {
        let resolved_agent_dir = resolved_skill_agent_dir(
            &instance,
            &provider,
            payload_instance_id.as_deref(),
            input.agent_dir.as_deref(),
        );
        let environment = if instance.has_environment {
            Some(instance.environment.as_slice())
        } else {
            None
        };
        let sdk_agent_dir = default_pi_sdk_agent_dir(home);
        let effective_agent_dir = resolve_pi_native_agent_dir(
            &instance.instance_id,
            resolved_agent_dir.as_deref(),
            environment,
            home,
            state_dir,
            &sdk_agent_dir,
        );
        let package_environment = pi_package_process_environment(&instance);
        match native_pi_skills_with_environment(
            &cwd,
            home,
            &effective_agent_dir,
            &package_environment,
        ) {
            Ok(skills) => native = skills,
            Err(error) => {
                eprintln!(
                    "provider-native skill discovery failed; serving the Synara skills catalog only: {}",
                    error
                );
            }
        }
        native_source = Some("pi.sdk".to_string());
    }
    let merged = dedupe(native.into_iter().chain(catalog).collect());
    let disabled = disabled_names_from(settings);
    let skills: Vec<Value> = merged
        .into_iter()
        .filter(|s| {
            s.get("name")
                .and_then(|n| n.as_str())
                .map(|n| !disabled.contains(&skill_name_key(n)))
                .unwrap_or(true)
        })
        .collect();
    let source = native_source
        .map(|source| format!("{source}+synara.catalog"))
        .unwrap_or_else(|| "synara.catalog".to_string());
    Ok(json!({
        "skills": skills,
        "source": source,
        "cached": native_cached,
    }))
}

fn list_skills(payload: &Value) -> Result<Value, WsErr> {
    let settings = crate::server_settings::current();
    let home = home_dir();
    let state_dir = PathBuf::from(crate::todo::state_dir());
    let synara_base = state_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_dir.clone());
    list_skills_with_context(payload, &settings, &home, &synara_base, &state_dir)
}

// ── Composer capabilities ────────────────────────────────────────────

fn provider_enabled(payload: &Value) -> Result<bool, WsErr> {
    let settings = crate::server_settings::current();
    Ok(resolved_discovery_instance(&settings, payload)?.enabled)
}

fn composer_capabilities(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .ok_or_else(|| err("provider is required"))?
        .to_string();
    let enabled = provider_enabled(payload)?;
    // (nativeSlash, pluginMentions, pluginDiscovery, runtimeModelList,
    //  threadCompaction, threadImport) per adapter; skill mentions/discovery are
    // always true for enabled providers because the Synara catalog backs them.
    let caps = match provider.as_str() {
        "codex" => (false, true, true, true, true, true),
        "claudeAgent" => (true, false, false, true, false, true),
        "cursor" => (false, false, false, true, false, true),
        "antigravity" => (false, false, false, true, false, false),
        "grok" => (false, false, false, true, true, false),
        "droid" => (true, true, true, true, false, true),
        "opencode" => (true, false, false, true, true, true),
        "pi" => (true, false, false, true, true, false),
        "devin" => (true, false, false, true, true, false),
        "omp" => (true, false, false, true, false, true),
        _ => (false, false, false, false, false, false),
    };
    Ok(json!({
        "provider": provider,
        "supportsSkillMentions": enabled,
        "supportsSkillDiscovery": enabled,
        "supportsNativeSlashCommandDiscovery": enabled && caps.0,
        "supportsPluginMentions": enabled && caps.1,
        "supportsPluginDiscovery": enabled && caps.2,
        "supportsRuntimeModelList": enabled && caps.3,
        "supportsThreadCompaction": enabled && caps.4,
        "supportsThreadImport": enabled && caps.5,
    }))
}

// ── Factory (droid) plugin marketplaces ──────────────────────────────
// Mirrors FactoryPluginDiscovery.ts: `~/.factory/plugins/known_marketplaces.json`
// registers install locations; each marketplace has
// `.factory-plugin/marketplace.json` listing plugins, each plugin dir has
// `.factory-plugin/plugin.json`. Enabled state comes from layered settings
// files' `enabledPlugins` maps.

fn read_json_record(path: &Path) -> Option<serde_json::Map<String, Value>> {
    let v: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    v.as_object().cloned()
}

fn str_field(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn factory_enabled_plugins(
    factory_dir: &Path,
    cwd: Option<&str>,
) -> std::collections::HashMap<String, bool> {
    let mut enabled = std::collections::HashMap::new();
    let mut sources: Vec<Option<Value>> = Vec::new();
    if let Some(flags) = read_json_record(&factory_dir.join("cache/feature-flags.json")) {
        let cli_defaults = flags
            .get("configs")
            .and_then(|c| c.get("cli_default_settings"))
            .and_then(|d| d.get("enabledPlugins"))
            .cloned();
        sources.push(cli_defaults);
    }
    sources.push(
        read_json_record(&factory_dir.join("settings.json"))
            .and_then(|r| r.get("enabledPlugins").cloned()),
    );
    sources.push(
        read_json_record(&factory_dir.join("settings.local.json"))
            .and_then(|r| r.get("enabledPlugins").cloned()),
    );
    if let Some(cwd) = cwd {
        let base = Path::new(cwd).join(".factory");
        sources.push(
            read_json_record(&base.join("settings.json"))
                .and_then(|r| r.get("enabledPlugins").cloned()),
        );
        sources.push(
            read_json_record(&base.join("settings.local.json"))
                .and_then(|r| r.get("enabledPlugins").cloned()),
        );
    }
    for source in sources.into_iter().flatten() {
        if let Some(map) = source.as_object() {
            for (id, value) in map {
                if let Some(b) = value.as_bool() {
                    enabled.insert(id.clone(), b);
                }
            }
        }
    }
    enabled
}

fn marketplace_registrations(factory_dir: &Path) -> Vec<(String, PathBuf)> {
    let Some(known) = read_json_record(&factory_dir.join("plugins/known_marketplaces.json")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, raw) in &known {
        if let Some(path) = str_field(raw.get("installLocation")) {
            out.push((name.clone(), factory_dir.join(path)));
        }
    }
    out
}

fn resolve_plugin_path(marketplace: &Path, source: &str) -> Option<PathBuf> {
    let resolved = marketplace.join(source);
    let normalized = resolved.canonicalize().unwrap_or(resolved);
    let normalized_marketplace = marketplace
        .canonicalize()
        .unwrap_or_else(|_| marketplace.to_path_buf());
    if path_within(&normalized_marketplace, &normalized) {
        Some(normalized)
    } else {
        None
    }
}

fn plugin_descriptor(
    marketplace_name: &str,
    marketplace_path: &Path,
    entry: &Value,
    enabled: &std::collections::HashMap<String, bool>,
) -> Option<Value> {
    let name = str_field(entry.get("name"))?;
    let source = str_field(entry.get("source"))?;
    let path = resolve_plugin_path(marketplace_path, &source)?;
    let manifest = read_json_record(&path.join(".factory-plugin/plugin.json"));
    let id = format!("{name}@{marketplace_name}");
    let installed = enabled.contains_key(&id);
    let description = manifest
        .as_ref()
        .and_then(|m| str_field(m.get("description")))
        .or_else(|| str_field(entry.get("description")));
    let developer_name = manifest
        .as_ref()
        .and_then(|m| m.get("author"))
        .and_then(|a| str_field(a.get("name")));
    let category = str_field(entry.get("category"));
    let display = manifest
        .as_ref()
        .and_then(|m| str_field(m.get("name")))
        .unwrap_or_else(|| name.clone());
    let mut interface = json!({"displayName": display});
    if let Some(d) = description.clone() {
        interface["shortDescription"] = json!(d);
    }
    if let Some(d) = developer_name {
        interface["developerName"] = json!(d);
    }
    if let Some(c) = category {
        interface["category"] = json!(c);
    }
    Some(json!({
        "id": id,
        "name": name,
        "source": {"type": "local", "path": path.to_string_lossy()},
        "installed": installed,
        "enabled": enabled.get(&format!("{name}@{marketplace_name}")).copied().unwrap_or(false),
        "installPolicy": if installed { "INSTALLED_BY_DEFAULT" } else { "AVAILABLE" },
        "authPolicy": "ON_USE",
        "interface": interface,
    }))
}

fn factory_dir() -> PathBuf {
    home_dir().join(".factory")
}

fn list_factory_plugins(cwd: Option<&str>) -> Value {
    let factory = factory_dir();
    let registrations = marketplace_registrations(&factory);
    let enabled = factory_enabled_plugins(&factory, cwd);
    let mut errors = Vec::new();
    let mut marketplaces = Vec::new();
    for (name, path) in registrations {
        let manifest = read_json_record(&path.join(".factory-plugin/marketplace.json"));
        let Some(manifest) = manifest else {
            errors.push(json!({
                "marketplacePath": path.to_string_lossy(),
                "message": "Factory marketplace manifest is missing or invalid.",
            }));
            continue;
        };
        let plugins: Vec<Value> = manifest
            .get("plugins")
            .and_then(|p| p.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|e| plugin_descriptor(&name, &path, e, &enabled))
                    .collect()
            })
            .unwrap_or_default();
        let display = str_field(manifest.get("name")).unwrap_or_else(|| name.clone());
        marketplaces.push(json!({
            "name": name,
            "path": path.to_string_lossy(),
            "interface": {"displayName": display},
            "plugins": plugins,
        }));
    }
    json!({
        "marketplaces": marketplaces,
        "marketplaceLoadErrors": errors,
        "remoteSyncError": Value::Null,
        "featuredPluginIds": [],
        "source": "factory-local-marketplaces",
        "cached": false,
    })
}

fn read_factory_plugin(
    marketplace_path: &str,
    plugin_name: &str,
    cwd: Option<&str>,
) -> Option<Value> {
    let factory = factory_dir();
    let resolved =
        canon(Path::new(marketplace_path)).unwrap_or_else(|| PathBuf::from(marketplace_path));
    let (mp_name, mp_path) = marketplace_registrations(&factory)
        .into_iter()
        .find(|(_, p)| canon(p).unwrap_or_else(|| p.clone()) == resolved)?;
    let manifest = read_json_record(&mp_path.join(".factory-plugin/marketplace.json"))?;
    let entry = manifest
        .get("plugins")?
        .as_array()?
        .iter()
        .find(|p| str_field(p.get("name")).as_deref() == Some(plugin_name))?
        .clone();
    let source = str_field(entry.get("source"))?;
    let path = resolve_plugin_path(&mp_path, &source)?;
    let enabled = factory_enabled_plugins(&factory, cwd);
    let summary = plugin_descriptor(&mp_name, &mp_path, &entry, &enabled)?;
    let plugin_manifest = read_json_record(&path.join(".factory-plugin/plugin.json"));
    let description = plugin_manifest
        .as_ref()
        .and_then(|m| str_field(m.get("description")))
        .or_else(|| str_field(entry.get("description")));
    let root = SkillRoot {
        path: path.join("skills"),
        scope: "project",
        include_md: false,
        follow_symlinks: true,
        namespace: None,
    };
    // Scope label is provider-specific ("factory-plugin:<name>"); patch after scan.
    let skills: Vec<Value> = descriptors_from_roots(&[root])
        .into_iter()
        .map(|mut s| {
            s["scope"] = json!(format!("factory-plugin:{plugin_name}"));
            s
        })
        .collect();
    let mut plugin = json!({
        "marketplaceName": mp_name,
        "marketplacePath": mp_path.to_string_lossy(),
        "summary": summary,
        "skills": skills,
        "apps": [],
        "mcpServers": [],
    });
    if let Some(d) = description {
        plugin["description"] = json!(d);
    }
    Some(json!({
        "plugin": plugin,
        "source": "factory-local-marketplace",
        "cached": false,
    }))
}

fn list_plugins(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .ok_or_else(|| err("provider is required"))?;
    let empty = |source: &str| {
        json!({
            "marketplaces": [],
            "marketplaceLoadErrors": [],
            "remoteSyncError": Value::Null,
            "featuredPluginIds": [],
            "source": source,
            "cached": false,
        })
    };
    if !provider_enabled(payload)? {
        return Ok(empty("disabled"));
    }
    if provider == "codex" {
        return crate::codex_runner::discover_plugins(
            payload.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
            payload.get("instanceId").and_then(|v| v.as_str()).filter(|value| !value.is_empty()),
            payload.get("threadId").and_then(|v| v.as_str()),
            payload
                .get("forceReload")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            payload
                .get("forceRemoteSync")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        );
    }
    if provider != "droid" {
        return Ok(empty("unsupported"));
    }
    Ok(list_factory_plugins(
        payload.get("cwd").and_then(|v| v.as_str()),
    ))
}

fn read_plugin(payload: &Value) -> Result<Value, WsErr> {
    let provider = payload
        .get("provider")
        .and_then(|v| v.as_str())
        .ok_or_else(|| err("provider is required"))?;
    if !provider_enabled(payload)? {
        return Err(err(format!(
            "Provider instance '{}' is disabled in Synara settings.",
            payload
                .get("instanceId")
                .and_then(|v| v.as_str())
                .unwrap_or(provider)
        )));
    }
    let marketplace_path = payload
        .get("marketplacePath")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| err("marketplacePath is required"))?;
    let plugin_name = payload
        .get("pluginName")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| err("pluginName is required"))?;
    if provider == "codex" {
        return crate::codex_runner::read_plugin_detail(
            payload.get("cwd").and_then(|v| v.as_str()).unwrap_or(""),
            payload.get("instanceId").and_then(|v| v.as_str()).filter(|value| !value.is_empty()),
            payload.get("threadId").and_then(|v| v.as_str()),
            marketplace_path,
            plugin_name,
        );
    }
    if provider != "droid" {
        return Err(err(format!(
            "Plugin discovery is unavailable for provider '{provider}'."
        )));
    }
    read_factory_plugin(
        marketplace_path,
        plugin_name,
        payload.get("cwd").and_then(|v| v.as_str()),
    )
    .ok_or_else(|| err("Failed to read the Factory plugin."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(name: &str) -> PathBuf {
        let unique = format!(
            "synara-skills-catalog-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    fn set_path_modified(path: &Path, modified: std::time::SystemTime) {
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(path)
                .expect("open directory for mtime update")
        };
        #[cfg(not(windows))]
        let file = std::fs::File::open(path).expect("open path for mtime update");
        file.set_modified(modified).expect("set modification time");
    }

    #[test]
    fn resolve_plugin_path_accepts_child_after_platform_canonicalization() {
        let root = test_root("child");
        let child = root.join("plugin");
        fs::create_dir_all(&child).expect("create plugin fixture");
        let resolved = resolve_plugin_path(&root, "plugin");
        assert_eq!(resolved, child.canonicalize().ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_plugin_path_rejects_marketplace_escape() {
        let root = test_root("escape");
        let outside_name = format!(
            "{}-outside",
            root.file_name().expect("test root name").to_string_lossy()
        );
        let outside = root.parent().expect("temp parent").join(&outside_name);
        fs::create_dir_all(&root).expect("create marketplace fixture");
        fs::create_dir_all(&outside).expect("create outside fixture");
        assert_eq!(resolve_plugin_path(&root, &format!("../{outside_name}")), None);
        let _ = fs::remove_dir_all(&outside);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn list_skills_requires_trimmed_nonempty_cwd() {
        for payload in [
            json!({"provider": "codex"}),
            json!({"provider": "codex", "cwd": ""}),
            json!({"provider": "codex", "cwd": "   "}),
            json!({"provider": "codex", "cwd": null}),
        ] {
            let error = handle("provider.listSkills", &payload)
                .expect_err("provider.listSkills must require cwd");
            assert_eq!(error.0, "cwd is required");
        }
        let error = handle("provider.listSkills", &json!({}))
            .expect_err("provider.listSkills must require provider");
        assert_eq!(error.0, "provider is required");
    }

    #[test]
    fn catalog_input_trims_and_ignores_blank_agent_dir() {
        let input = catalog_input(&json!({
            "provider": "pi",
            "cwd": " /repo ",
            "agentDir": " /profiles/pi ",
        }));
        assert_eq!(input.agent_dir.as_deref(), Some("/profiles/pi"));

        let blank = catalog_input(&json!({
            "provider": "omp",
            "cwd": "/repo",
            "agentDir": "   ",
        }));
        assert_eq!(blank.agent_dir, None);
    }

    #[test]
    fn pi_and_omp_home_roots_use_the_configured_agent_dir() {
        let home = Path::new("/home/tester");
        let claude = Path::new("/home/tester/.claude");
        let base = Path::new("/home/tester/.synara");

        assert_eq!(
            home_roots_for_origin("pi", home, claude, base, Some("/profiles/pi")),
            vec![PathBuf::from("/profiles/pi").join("skills")]
        );
        assert_eq!(
            home_roots_for_origin("omp", home, claude, base, Some("/profiles/omp")),
            vec![PathBuf::from("/profiles/omp").join("skills")]
        );
        assert_eq!(
            home_roots_for_origin("pi", home, claude, base, None),
            vec![home.join(".pi/agent").join("skills")]
        );
        assert_eq!(
            home_roots_for_origin("omp", home, claude, base, None),
            vec![home.join(".omp/agent").join("skills")]
        );
    }

    fn write_test_skill(dir: &Path, file_name: &str, frontmatter: &str) -> PathBuf {
        fs::create_dir_all(dir).expect("create skill dir");
        let path = dir.join(file_name);
        fs::write(&path, format!("---\n{frontmatter}\n---\n\n# skill\n")).expect("write skill");
        path
    }

    fn field<'a>(fields: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
        fields
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value)
    }

    fn test_instance(
        driver: &str,
        instance_id: &str,
        config: Value,
    ) -> crate::provider_instances::ResolvedInstance {
        crate::provider_instances::ResolvedInstance {
            instance_id: instance_id.to_string(),
            driver: driver.to_string(),
            display_name: driver.to_string(),
            enabled: true,
            is_default: instance_id == driver,
            config,
            environment: Vec::new(),
            has_environment: false,
        }
    }

    #[test]
    fn parse_frontmatter_matches_block_scalar_and_metadata_contract() {
        let fields = parse_frontmatter(
            "---\nname: check-code\ndescription: >-\n  Review recent code changes\n  before they are merged.\n\n  Use it after every edit.\nsummary: |\n  First line\n    indented line\nmetadata:\n  env:\n    - name: API_KEY\n      description: Service key\nlicense: MIT\n---\n",
        );
        assert_eq!(field(&fields, "name"), Some(&json!("check-code")));
        assert_eq!(
            field(&fields, "description"),
            Some(&json!(
                "Review recent code changes before they are merged.\nUse it after every edit."
            ))
        );
        assert_eq!(
            field(&fields, "summary"),
            Some(&json!("First line\n  indented line"))
        );
        assert_eq!(field(&fields, "license"), Some(&json!("MIT")));
        assert_eq!(field(&fields, "metadata"), None);
        assert_eq!(field(&fields, "short-description"), None);

        let metadata = parse_frontmatter(
            "---\nname: codex-style\ndescription: Long description\nmetadata:\n  short-description: Short text\n---\n",
        );
        assert_eq!(field(&metadata, "name"), Some(&json!("codex-style")));
        assert_eq!(
            field(&metadata, "description"),
            Some(&json!("Long description"))
        );
        assert_eq!(
            field(&metadata, "short-description"),
            Some(&json!("Short text"))
        );
    }

    #[test]
    fn parse_frontmatter_accepts_fence_whitespace_and_lenient_fallback() {
        let fields = parse_frontmatter(
            "---  \nname: loose\ndescription: Use when: the user asks for it\n---   \n",
        );
        assert_eq!(field(&fields, "name"), Some(&json!("loose")));
        assert_eq!(
            field(&fields, "description"),
            Some(&json!("Use when: the user asks for it"))
        );
        assert!(parse_frontmatter("---\nname: unclosed\n").is_empty());
        assert!(parse_frontmatter("plain markdown").is_empty());
    }

    #[test]
    fn collect_skill_paths_orders_markdown_and_skill_dirs_deterministically() {
        let root = test_root("collect");
        let skill_a = root.join("a-skill");
        let skill_b = root.join("b-skill");
        fs::create_dir_all(&skill_a).expect("create a");
        fs::create_dir_all(&skill_b).expect("create b");
        let alpha = root.join("alpha.md");
        let zeta = root.join("zeta.md");
        let a_skill = write_test_skill(&skill_a, "SKILL.md", "name: a\ndescription: A");
        let b_skill = write_test_skill(&skill_b, "SKILL.md", "name: b\ndescription: B");
        fs::write(&alpha, "---\nname: alpha\ndescription: A\n---\n").expect("write alpha");
        fs::write(&zeta, "---\nname: zeta\ndescription: Z\n---\n").expect("write zeta");

        assert_eq!(
            collect_skill_paths(&root, 0, true, true),
            vec![
                alpha.clone(),
                zeta.clone(),
                a_skill.clone(),
                b_skill.clone()
            ]
        );
        assert_eq!(
            collect_skill_paths(&root, 0, false, true),
            vec![a_skill, b_skill]
        );

        let single = test_root("collect-single");
        let root_skill = write_test_skill(&single, "SKILL.md", "name: root\ndescription: Root");
        fs::write(single.join("ignored.md"), "---\nname: ignored\n---\n").expect("write ignored");
        write_test_skill(
            &single.join("child"),
            "SKILL.md",
            "name: child\ndescription: Child",
        );
        assert_eq!(
            collect_skill_paths(&single, 0, true, true),
            vec![root_skill]
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&single);
    }

    #[test]
    fn pi_skill_collection_matches_pi_and_agents_modes() {
        let root = test_root("pi-modes");
        for (relative, body) in [
            ("root-b.md", "---\nname: root-b\ndescription: B\n---\n"),
            ("root-a.md", "---\nname: root-a\ndescription: A\n---\n"),
            (
                ".hidden/hidden.md",
                "---\nname: hidden\ndescription: H\n---\n",
            ),
            (
                "node_modules/pkg/mod.md",
                "---\nname: mod\ndescription: M\n---\n",
            ),
            (
                "nested/direct.md",
                "---\nname: direct\ndescription: D\n---\n",
            ),
            (
                "nested/deeper/child.md",
                "---\nname: child\ndescription: C\n---\n",
            ),
            (
                "nested/skill/SKILL.md",
                "---\nname: nested-skill\ndescription: N\n---\n",
            ),
        ] {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(path, body).expect("write skill");
        }

        let pi_files = collect_pi_skill_files(&root, PiSkillMode::Pi);
        let pi_names: Vec<String> = pi_files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(pi_names.contains(&"root-a.md".to_string()));
        assert!(pi_names.contains(&"root-b.md".to_string()));
        assert!(pi_names.contains(&"SKILL.md".to_string()));
        assert!(!pi_names.contains(&"hidden.md".to_string()));
        assert!(!pi_names.contains(&"mod.md".to_string()));
        assert!(!pi_names.contains(&"direct.md".to_string()));
        assert_eq!(pi_files, collect_pi_skill_files(&root, PiSkillMode::Pi));

        let agents_files = collect_pi_skill_files(&root, PiSkillMode::Agents);
        let agents_names: Vec<String> = agents_files
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(!agents_names.contains(&"root-a.md".to_string()));
        assert!(agents_names.contains(&"direct.md".to_string()));
        assert!(agents_names.contains(&"child.md".to_string()));
        assert!(agents_names.contains(&"SKILL.md".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_skill_collection_respects_gitignore_ignore_and_fdignore() {
        let root = test_root("pi-ignore");
        let write = |relative: &str, body: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("ignore fixture parent")).expect("mkdir");
            fs::write(path, body).expect("write ignore fixture");
        };
        write(
            ".gitignore",
            "# comment\nignored-dir/\nroot-ignored.md\nreinclude.md\n!reinclude.md\nanywhere-skip\nnested/anchored/SKILL.md\n",
        );
        write(".ignore", "ignore-file.md\n");
        write(".fdignore", "fdignore-file.md\n");
        write("nested/.ignore", "sub-blocked/\n");
        write("reinclude.md", "---\nname: reinclude\ndescription: R\n---\n");
        write(
            "root-ignored.md",
            "---\nname: root-ignored\ndescription: R\n---\n",
        );
        write(
            "ignore-file.md",
            "---\nname: ignore-file\ndescription: I\n---\n",
        );
        write(
            "fdignore-file.md",
            "---\nname: fdignore-file\ndescription: F\n---\n",
        );
        write(
            "ignored-dir/SKILL.md",
            "---\nname: ignored-dir\ndescription: D\n---\n",
        );
        write(
            "nested/anchored/SKILL.md",
            "---\nname: anchored\ndescription: A\n---\n",
        );
        write(
            "nested/kept/SKILL.md",
            "---\nname: kept\ndescription: K\n---\n",
        );
        write(
            "nested/anywhere-skip/SKILL.md",
            "---\nname: anywhere-skip\ndescription: S\n---\n",
        );
        write(
            "nested/sub-blocked/SKILL.md",
            "---\nname: sub-blocked\ndescription: B\n---\n",
        );

        let files = collect_pi_skill_files(&root, PiSkillMode::Pi);
        let names: Vec<String> = files
            .iter()
            .map(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(names.contains(&"reinclude.md".to_string()));
        assert!(names.contains(&"SKILL.md".to_string()));
        let relative: Vec<String> = files
            .iter()
            .map(|path| pi_relative_posix(&root, path))
            .collect();
        assert!(relative.contains(&"reinclude.md".to_string()));
        assert!(relative.contains(&"nested/kept/SKILL.md".to_string()));
        assert!(!relative.contains(&"nested/anchored/SKILL.md".to_string()));
        assert!(!relative.contains(&"ignored-dir/SKILL.md".to_string()));
        assert!(!relative.contains(&"nested/anywhere-skip/SKILL.md".to_string()));
        assert!(!relative.contains(&"nested/sub-blocked/SKILL.md".to_string()));
        assert!(!relative.contains(&"root-ignored.md".to_string()));
        assert!(!relative.contains(&"ignore-file.md".to_string()));
        assert!(!relative.contains(&"fdignore-file.md".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_package_and_auto_skills_honor_directory_ignore_files() {
        let root = test_root("pi-ignore-package");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let package_root = root.join("local-pkg");
        fs::create_dir_all(home.join(".agents/skills")).expect("create home agents");
        fs::create_dir_all(agent_dir.join("skills")).expect("create agent skills");
        fs::create_dir_all(cwd.join(".pi")).expect("create project pi dir");
        fs::create_dir_all(package_root.join("skills")).expect("create package skills");

        write_test_skill(
            &package_root.join("skills/package-kept"),
            "SKILL.md",
            "name: package-kept\ndescription: Package kept",
        );
        write_test_skill(
            &package_root.join("skills/package-skipped"),
            "SKILL.md",
            "name: package-skipped\ndescription: Package skipped",
        );
        fs::write(
            package_root.join("skills/.gitignore"),
            "package-skipped/\n",
        )
        .expect("write package gitignore");

        write_test_skill(
            &agent_dir.join("skills/auto-kept"),
            "SKILL.md",
            "name: auto-kept\ndescription: Auto kept",
        );
        write_test_skill(
            &agent_dir.join("skills/auto-skipped"),
            "SKILL.md",
            "name: auto-skipped\ndescription: Auto skipped",
        );
        fs::write(agent_dir.join("skills/.ignore"), "auto-skipped/\n")
            .expect("write auto ignore");

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": [package_root.to_string_lossy()],
                "defaultProjectTrust": "always",
            })
            .to_string(),
        )
        .expect("write agent settings");
        fs::create_dir_all(cwd.join(".pi")).expect("create project pi");
        fs::write(cwd.join(".pi").join("settings.json"), "{}")
            .expect("write project settings");

        let fake_bin = root.join("bin");
        fs::create_dir_all(&fake_bin).expect("create fake bin");
        let environment = pi_test_environment(&fake_bin);
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("discover ignored resources");
        assert_eq!(
            pi_skill_names(&skills),
            vec!["auto-kept", "package-kept"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_descriptor_requires_description_and_rejects_malformed_yaml() {
        let root = test_root("pi-descriptor");
        let valid = write_test_skill(
            &root.join("skills/native-review"),
            "SKILL.md",
            "name: native-review\ndescription: Review changes\ndisable-model-invocation: true",
        );
        let descriptor = read_pi_skill_descriptor(&valid, "auto").expect("valid pi descriptor");
        assert_eq!(descriptor["name"], json!("native-review"));
        assert_eq!(descriptor["description"], json!("Review changes"));
        assert_eq!(descriptor["enabled"], json!(false));
        assert_eq!(descriptor["scope"], json!("auto"));
        assert_eq!(descriptor["path"], json!(valid.to_string_lossy()));

        let missing = write_test_skill(&root.join("skills/missing"), "SKILL.md", "name: missing");
        assert!(read_pi_skill_descriptor(&missing, "auto").is_none());

        let malformed = write_test_skill(
            &root.join("skills/malformed"),
            "SKILL.md",
            "name: malformed\ndescription: Use when: the user asks for it",
        );
        assert!(read_pi_skill_descriptor(&malformed, "auto").is_none());

        let direct_dir = root.join("direct");
        fs::create_dir_all(&direct_dir).expect("create direct dir");
        let direct = direct_dir.join("review.md");
        fs::write(
            &direct,
            "---\ndescription: Direct markdown skill\n---\nbody\n",
        )
        .expect("write direct");
        let direct_descriptor =
            read_pi_skill_descriptor(&direct, "local").expect("direct markdown descriptor");
        assert_eq!(direct_descriptor["name"], json!("direct"));
        assert_eq!(direct_descriptor["enabled"], json!(true));
        assert_eq!(direct_descriptor["scope"], json!("local"));

        let catalog_descriptor =
            read_skill_descriptor(&direct, "pi", None).expect("catalog direct descriptor");
        assert_eq!(catalog_descriptor["name"], json!("review"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_native_skill_roots_follow_pi_order_and_stop_at_git_root() {
        let root = test_root("pi-roots");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let repo = root.join("repo");
        let cwd = repo.join("packages/app");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(repo.join(".git")).expect("create git marker");

        let roots: Vec<(PathBuf, PiSkillMode)> =
            pi_auto_skill_roots(&cwd, &home, &agent_dir, true)
                .into_iter()
                .map(|root| (root.path, root.mode))
                .collect();
        let expected = vec![
            (cwd.join(".pi/skills"), PiSkillMode::Pi),
            (cwd.join(".agents/skills"), PiSkillMode::Agents),
            (repo.join("packages/.agents/skills"), PiSkillMode::Agents),
            (repo.join(".agents/skills"), PiSkillMode::Agents),
            (agent_dir.join("skills"), PiSkillMode::Pi),
            (home.join(".agents/skills"), PiSkillMode::Agents),
        ];
        assert_eq!(roots, expected);

        let untrusted_roots: Vec<(PathBuf, PiSkillMode)> =
            pi_auto_skill_roots(&cwd, &home, &agent_dir, false)
                .into_iter()
                .map(|root| (root.path, root.mode))
                .collect();
        assert_eq!(
            untrusted_roots,
            vec![
                (agent_dir.join("skills"), PiSkillMode::Pi),
                (home.join(".agents/skills"), PiSkillMode::Agents),
            ]
        );

        let home_cwd = home.join("projects/app");
        fs::create_dir_all(&home_cwd).expect("create home cwd");
        let home_roots = pi_auto_skill_roots(&home_cwd, &home, &agent_dir, true);
        assert_eq!(
            home_roots
                .iter()
                .filter(|root| same_skill_path(&root.path, &home.join(".agents/skills")))
                .count(),
            1
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_native_skills_respects_roots_parsing_collisions_and_deduplication() {
        let root = test_root("pi-native");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        fs::create_dir_all(&cwd).expect("create cwd");

        let direct_dir = agent_dir.join("skills");
        fs::create_dir_all(&direct_dir).expect("create agent skills");
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProjectTrust":"always"}"#,
        )
        .expect("write agent settings");
        let direct = direct_dir.join("direct.md");
        fs::write(&direct, "---\nname: direct\ndescription: Direct\n---\n").expect("write direct");
        write_test_skill(
            &direct_dir.join("native-one"),
            "SKILL.md",
            "name: native-one\ndescription: Native one",
        );
        write_test_skill(&direct_dir.join("broken"), "SKILL.md", "name: broken");
        write_test_skill(
            &direct_dir.join("malformed"),
            "SKILL.md",
            "name: malformed\ndescription: Use when: user asks",
        );
        let project_shared = write_test_skill(
            &cwd.join(".pi").join("skills").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: Project copy",
        );
        write_test_skill(
            &direct_dir.join("shared"),
            "SKILL.md",
            "name: shared\ndescription: User copy",
        );
        write_test_skill(
            &home.join(".agents").join("skills").join("agent-only"),
            "SKILL.md",
            "name: agent-only\ndescription: Agent skill",
        );
        let duplicate_name = write_test_skill(
            &cwd.join(".agents").join("skills").join("twin-a"),
            "SKILL.md",
            "name: twin\ndescription: First twin",
        );
        write_test_skill(
            &cwd.join(".agents").join("skills").join("twin-b"),
            "SKILL.md",
            "name: twin\ndescription: Second twin",
        );

        let skills = native_pi_skills(&cwd.to_string_lossy(), &home, &agent_dir);
        let by_name: std::collections::HashMap<String, &Value> = skills
            .iter()
            .filter_map(|skill| {
                skill
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|name| (name.to_string(), skill))
            })
            .collect();
        assert!(by_name.contains_key("direct"));
        assert!(by_name.contains_key("native-one"));
        assert!(by_name.contains_key("agent-only"));
        assert!(!by_name.contains_key("broken"));
        assert!(!by_name.contains_key("malformed"));
        assert_eq!(
            by_name["shared"]["path"],
            json!(project_shared.to_string_lossy())
        );
        assert_eq!(by_name["shared"]["scope"], json!("auto"));
        assert_eq!(
            by_name["twin"]["path"],
            json!(duplicate_name.to_string_lossy())
        );
        assert_eq!(
            skills
                .iter()
                .filter(|skill| skill["name"] == json!("twin"))
                .count(),
            1
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn pi_skill_names(skills: &[Value]) -> Vec<String> {
        skills
            .iter()
            .filter_map(|skill| {
                skill
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    fn pi_skill_by_name<'a>(skills: &'a [Value], name: &str) -> &'a Value {
        skills
            .iter()
            .find(|skill| skill["name"] == json!(name))
            .unwrap_or_else(|| panic!("missing pos skill {name}"))
    }

    fn write_pi_trust(agent_dir: &Path, decisions: &[(&Path, bool)]) {
        let mut record = serde_json::Map::new();
        for (path, trusted) in decisions {
            record.insert(pi_trust_store_key(path), Value::Bool(*trusted));
        }
        fs::create_dir_all(agent_dir).expect("create agent dir");
        fs::write(
            agent_dir.join("trust.json"),
            Value::Object(record).to_string(),
        )
        .expect("write pi trust store");
    }

    fn pi_project_trusted(cwd: &str, home_dir: &Path, agent_dir: &Path) -> bool {
        resolve_pi_project_trusted(cwd, home_dir, agent_dir).expect("resolve project trust")
    }

    #[test]
    fn pi_settings_paths_trust_and_precedence_match_pi_resource_order() {
        let root = test_root("pi-settings");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&agent_dir).expect("create agent dir");
        fs::create_dir_all(&home).expect("create home");

        let project_dir = cwd.join(".pi");
        fs::create_dir_all(&project_dir).expect("create project config");
        let project_settings = json!({
            "skills": [
                "project-extra",
                "project-extra/**",
                "!draft",
                "!forced",
                "+skills/forced",
                "-skills/blocked-auto",
                "-skills/agents-blocked",
                "-project-extra/project-blocked/SKILL.md",
            ]
        });
        fs::write(
            project_dir.join("settings.json"),
            project_settings.to_string(),
        )
        .expect("write project settings");
        write_test_skill(
            &project_dir.join("project-extra").join("local-skill"),
            "SKILL.md",
            "name: local-skill\ndescription: Project local",
        );
        write_test_skill(
            &project_dir.join("project-extra").join("project-blocked"),
            "SKILL.md",
            "name: project-blocked\ndescription: Excluded project local",
        );
        write_test_skill(
            &project_dir.join("project-extra").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: Project local shared",
        );
        let project_shared = project_dir
            .join("project-extra")
            .join("shared")
            .join("SKILL.md");
        write_test_skill(
            &project_dir.join("skills").join("auto-project"),
            "SKILL.md",
            "name: auto-project\ndescription: Project auto",
        );
        write_test_skill(
            &project_dir.join("skills").join("blocked-auto"),
            "SKILL.md",
            "name: blocked-auto\ndescription: Excluded project auto",
        );
        write_test_skill(
            &project_dir.join("skills").join("draft"),
            "SKILL.md",
            "name: draft\ndescription: Excluded draft",
        );
        write_test_skill(
            &project_dir.join("skills").join("forced"),
            "SKILL.md",
            "name: forced\ndescription: Force included",
        );
        write_test_skill(
            &project_dir.join("skills").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: Project auto shared",
        );
        write_test_skill(
            &cwd.join(".agents").join("skills").join("agents-blocked"),
            "SKILL.md",
            "name: agents-blocked\ndescription: Excluded agents",
        );
        write_test_skill(
            &cwd.join(".agents").join("skills").join("agents-project"),
            "SKILL.md",
            "name: agents-project\ndescription: Project agents",
        );

        let agent_settings = json!({
            "skills": [
                "user-extra",
                "~/global-extra",
                "!user-draft",
                "-skills/user-blocked",
                "-skills/home-blocked",
                "-user-extra/drop.md",
            ]
        });
        fs::write(agent_dir.join("settings.json"), agent_settings.to_string())
            .expect("write agent settings");
        write_test_skill(
            &agent_dir.join("user-extra").join("user-local"),
            "SKILL.md",
            "name: user-local\ndescription: User local",
        );
        write_test_skill(
            &agent_dir.join("user-extra"),
            "drop.md",
            "name: drop\ndescription: Excluded drop",
        );
        write_test_skill(
            &agent_dir.join("user-extra").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: User local shared",
        );
        write_test_skill(
            &home.join("global-extra").join("tilde-skill"),
            "SKILL.md",
            "name: tilde-skill\ndescription: Tilde expanded",
        );
        write_test_skill(
            &agent_dir.join("skills").join("user-auto"),
            "SKILL.md",
            "name: user-auto\ndescription: User auto",
        );
        write_test_skill(
            &agent_dir.join("skills").join("user-draft"),
            "SKILL.md",
            "name: user-draft\ndescription: Excluded user draft",
        );
        write_test_skill(
            &agent_dir.join("skills").join("user-blocked"),
            "SKILL.md",
            "name: user-blocked\ndescription: Excluded user blocked",
        );
        write_test_skill(
            &agent_dir.join("skills").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: User auto shared",
        );
        write_test_skill(
            &home
                .join(".agents")
                .join("skills")
                .join("home-agents"),
            "SKILL.md",
            "name: home-agents\ndescription: Home agents",
        );
        write_test_skill(
            &home
                .join(".agents")
                .join("skills")
                .join("home-blocked"),
            "SKILL.md",
            "name: home-blocked\ndescription: Excluded home agents",
        );

        write_pi_trust(&agent_dir, &[(&cwd, true)]);
        let skills = native_pi_skills(&cwd.to_string_lossy(), &home, &agent_dir);
        assert_eq!(
            pi_skill_names(&skills),
            vec![
                "local-skill",
                "shared",
                "auto-project",
                "forced",
                "agents-project",
                "user-local",
                "tilde-skill",
                "user-auto",
                "home-agents",
            ]
        );
        assert_eq!(pi_skill_by_name(&skills, "local-skill")["scope"], json!("local"));
        assert_eq!(pi_skill_by_name(&skills, "shared")["scope"], json!("local"));
        assert_eq!(
            pi_skill_by_name(&skills, "shared")["path"],
            json!(project_shared.to_string_lossy())
        );
        assert_eq!(pi_skill_by_name(&skills, "auto-project")["scope"], json!("auto"));
        assert_eq!(pi_skill_by_name(&skills, "forced")["scope"], json!("auto"));
        assert_eq!(pi_skill_by_name(&skills, "agents-project")["scope"], json!("auto"));
        assert_eq!(pi_skill_by_name(&skills, "user-local")["scope"], json!("local"));
        assert_eq!(pi_skill_by_name(&skills, "tilde-skill")["scope"], json!("local"));
        assert_eq!(pi_skill_by_name(&skills, "user-auto")["scope"], json!("auto"));
        assert_eq!(pi_skill_by_name(&skills, "home-agents")["scope"], json!("auto"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_project_trust_gates_settings_and_project_resources_reversibly() {
        let root = test_root("pi-trust");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&agent_dir).expect("create agent dir");
        fs::create_dir_all(&home).expect("create home");

        fs::create_dir_all(cwd.join(".pi")).expect("create project config dir");
        fs::write(
            cwd.join(".pi").join("settings.json"),
            json!({"skills": ["project-extra"]}).to_string(),
        )
        .expect("write project settings");
        write_test_skill(
            &cwd.join(".pi").join("project-extra").join("local-project"),
            "SKILL.md",
            "name: local-project\ndescription: Project local",
        );
        write_test_skill(
            &cwd.join(".pi").join("skills").join("auto-project"),
            "SKILL.md",
            "name: auto-project\ndescription: Project auto",
        );
        write_test_skill(
            &cwd.join(".agents").join("skills").join("agents-project"),
            "SKILL.md",
            "name: agents-project\ndescription: Project agents",
        );
        fs::write(
            agent_dir.join("settings.json"),
            json!({"skills": ["user-extra"]}).to_string(),
        )
        .expect("write agent settings");
        write_test_skill(
            &agent_dir.join("user-extra").join("user-local"),
            "SKILL.md",
            "name: user-local\ndescription: User local",
        );
        write_test_skill(
            &agent_dir.join("skills").join("user-auto"),
            "SKILL.md",
            "name: user-auto\ndescription: User auto",
        );
        write_test_skill(
            &home.join(".agents").join("skills").join("home-agents"),
            "SKILL.md",
            "name: home-agents\ndescription: Home agents",
        );

        assert!(!pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        let untrusted = native_pi_skills(&cwd.to_string_lossy(), &home, &agent_dir);
        assert_eq!(
            pi_skill_names(&untrusted),
            vec!["user-local", "user-auto", "home-agents"]
        );

        write_pi_trust(&agent_dir, &[(&cwd, true)]);
        assert!(pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        let trusted = native_pi_skills(&cwd.to_string_lossy(), &home, &agent_dir);
        assert_eq!(
            pi_skill_names(&trusted),
            vec![
                "local-project",
                "auto-project",
                "agents-project",
                "user-local",
                "user-auto",
                "home-agents",
            ]
        );
        assert_eq!(pi_skill_by_name(&trusted, "local-project")["scope"], json!("local"));
        assert_eq!(pi_skill_by_name(&trusted, "auto-project")["scope"], json!("auto"));

        write_pi_trust(&agent_dir, &[(&cwd, false)]);
        let denied = native_pi_skills(&cwd.to_string_lossy(), &home, &agent_dir);
        assert_eq!(
            pi_skill_names(&denied),
            vec!["user-local", "user-auto", "home-agents"]
        );

        write_pi_trust(&agent_dir, &[(&root, true)]);
        assert!(pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        write_pi_trust(&agent_dir, &[(&root, true), (&cwd, false)]);
        assert!(!pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));

        fs::write(agent_dir.join("trust.json"), "{}").expect("clear trust store");
        fs::write(
            agent_dir.join("settings.json"),
            json!({"defaultProjectTrust": "always", "skills": ["user-extra"]}).to_string(),
        )
        .expect("write always trust settings");
        assert!(pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        fs::write(
            agent_dir.join("settings.json"),
            json!({"defaultProjectTrust": "never", "skills": ["user-extra"]}).to_string(),
        )
        .expect("write never trust settings");
        assert!(!pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        fs::write(
            agent_dir.join("settings.json"),
            json!({"defaultProjectTrust": "ask", "skills": ["user-extra"]}).to_string(),
        )
        .expect("write ask trust settings");
        assert!(!pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));

        let bare = root.join("bare");
        fs::create_dir_all(bare.join(".pi")).expect("create bare pi dir");
        assert!(!pi_has_trust_requiring_project_resources(
            &bare.to_string_lossy(),
            &home
        ));
        assert!(pi_project_trusted(
            &bare.to_string_lossy(),
            &home,
            &agent_dir
        ));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_project_trust_store_rejects_malformed_or_unreadable_state() {
        let root = test_root("pi-trust-invalid");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&agent_dir).expect("create agent dir");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(cwd.join(".pi")).expect("create project config dir");
        fs::write(cwd.join(".pi").join("settings.json"), "{}").expect("write project settings");
        fs::write(
            agent_dir.join("settings.json"),
            json!({"defaultProjectTrust": "always"}).to_string(),
        )
        .expect("write always trust setting");
        let trust_path = agent_dir.join("trust.json");

        let missing = resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
            .expect("missing trust store falls back to defaultProjectTrust");
        assert!(missing);

        fs::write(&trust_path, "{not json").expect("write malformed trust store");
        let error = resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
            .expect_err("malformed trust JSON must fail trust resolution");
        assert!(
            error.starts_with(&format!("Failed to read trust store {}", trust_path.display())),
            "{error}"
        );
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &[],
        )
        .expect_err("malformed trust JSON must fail skill discovery");
        assert!(
            error.starts_with(&format!("Failed to read trust store {}", trust_path.display())),
            "{error}"
        );

        for invalid in ["null", "[]", "\"trusted\"", "true", "42"] {
            fs::write(&trust_path, invalid).expect("write non-object trust store");
            let error = resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
                .expect_err("non-object trust store must fail trust resolution");
            assert_eq!(
                error,
                format!(
                    "Invalid trust store {}: expected an object",
                    trust_path.display()
                )
            );
        }

        let key = pi_trust_store_key(&cwd);
        let unrelated = pi_trust_store_key(&root.join("elsewhere"));
        let mut invalid_record = serde_json::Map::new();
        invalid_record.insert(key.clone(), Value::Bool(true));
        invalid_record.insert(unrelated.clone(), Value::String("yes".to_string()));
        fs::write(&trust_path, Value::Object(invalid_record).to_string())
            .expect("write trust store with invalid value");
        let error = resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
            .expect_err("invalid trust value must fail trust resolution");
        assert_eq!(
            error,
            format!(
                "Invalid trust store {}: value for {} must be true, false, or null",
                trust_path.display(),
                serde_json::to_string(&unrelated).expect("serialize trust key")
            )
        );

        let mut null_record = serde_json::Map::new();
        null_record.insert(key.clone(), Value::Null);
        fs::write(&trust_path, Value::Object(null_record).to_string())
            .expect("write null trust entry");
        assert!(
            resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
                .expect("null trust entry falls back to defaultProjectTrust")
        );

        let parent_key = pi_trust_store_key(&root);
        let mut parent_record = serde_json::Map::new();
        parent_record.insert(parent_key, Value::Bool(true));
        parent_record.insert(key.clone(), Value::Null);
        fs::write(&trust_path, Value::Object(parent_record).to_string())
            .expect("write null trust entry with trusted parent");
        assert!(
            resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
                .expect("null trust entry does not override trusted ancestor")
        );

        let mut bom_record = serde_json::Map::new();
        bom_record.insert(key.clone(), Value::Bool(true));
        fs::write(
            &trust_path,
            format!("\u{feff}{}", Value::Object(bom_record)),
        )
        .expect("write BOM-prefixed trust store");
        assert!(
            resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
                .expect("BOM-prefixed trust store resolves")
        );

        fs::remove_file(&trust_path).expect("remove trust file");
        fs::create_dir(&trust_path).expect("replace trust store with directory");
        let error = resolve_pi_project_trusted(&cwd.to_string_lossy(), &home, &agent_dir)
            .expect_err("unreadable trust store must fail trust resolution");
        assert!(
            error.starts_with(&format!("Failed to read trust store {}", trust_path.display())),
            "{error}"
        );

        let bare = root.join("bare");
        fs::create_dir_all(bare.join(".pi")).expect("create bare pi dir");
        assert!(
            resolve_pi_project_trusted(&bare.to_string_lossy(), &home, &agent_dir)
                .expect("project without trust-requiring resources skips trust store")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_settings_migration_preserves_legacy_skill_directories() {
        let mut value = json!({
            "skills": {
                "enableSkillCommands": false,
                "customDirectories": ["legacy", "more"],
            }
        });
        pi_migrate_settings(&mut value);
        assert_eq!(value["skills"], json!(["legacy", "more"]));
        assert_eq!(value["enableSkillCommands"], json!(false));

        let mut legacy = json!({"skills": {"customDirectories": []}});
        pi_migrate_settings(&mut legacy);
        assert!(legacy.get("skills").is_none());

        let mut array = json!({"skills": ["a"], "enableSkillCommands": true});
        pi_migrate_settings(&mut array);
        assert_eq!(array["skills"], json!(["a"]));
        assert_eq!(array["enableSkillCommands"], json!(true));
    }

    #[test]
    fn pi_settings_read_lock_retries_until_busy_lock_is_released() {
        let root = test_root("pi-settings-lock-retry");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");
        write_test_skill(
            &agent_dir.join("local-extra").join("locked-skill"),
            "SKILL.md",
            "name: locked-skill\ndescription: Settings skill behind a lock",
        );
        let settings_path = agent_dir.join("settings.json");
        fs::write(
            &settings_path,
            json!({"skills": ["local-extra"]}).to_string(),
        )
        .expect("write settings");
        let lock_path = pi_settings_lock_path(&settings_path);
        fs::create_dir(&lock_path).expect("create competing settings lock");
        let releaser_lock = lock_path.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(35));
            fs::remove_dir(&releaser_lock).expect("release competing settings lock");
        });
        let environment = pi_test_environment(&fake_bin);
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("discover settings behind a briefly held lock");
        releaser.join().expect("join lock releaser");
        assert_eq!(pi_skill_names(&skills), vec!["locked-skill"]);
        assert!(!lock_path.exists(), "settings lock must be released");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_settings_read_lock_timeout_continues_with_empty_settings_scope() {
        let root = test_root("pi-settings-lock-timeout");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");
        write_test_skill(
            &agent_dir.join("local-extra").join("configured-skill"),
            "SKILL.md",
            "name: configured-skill\ndescription: Needs locked settings",
        );
        write_test_skill(
            &agent_dir.join("skills").join("auto-skill"),
            "SKILL.md",
            "name: auto-skill\ndescription: Auto-discovered skill",
        );
        let settings_path = agent_dir.join("settings.json");
        fs::write(
            &settings_path,
            json!({"skills": ["local-extra"]}).to_string(),
        )
        .expect("write settings");
        let lock_path = pi_settings_lock_path(&settings_path);
        fs::create_dir(&lock_path).expect("create held settings lock");
        let environment = pi_test_environment(&fake_bin);
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("locked settings scope must not fail discovery");
        assert_eq!(pi_skill_names(&skills), vec!["auto-skill"]);
        assert!(lock_path.exists(), "foreign held lock must not be removed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_settings_read_lock_recovers_stale_lock() {
        let root = test_root("pi-settings-lock-stale");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");
        write_test_skill(
            &agent_dir.join("local-extra").join("stale-skill"),
            "SKILL.md",
            "name: stale-skill\ndescription: Settings skill behind a stale lock",
        );
        let settings_path = agent_dir.join("settings.json");
        fs::write(
            &settings_path,
            json!({"skills": ["local-extra"]}).to_string(),
        )
        .expect("write settings");
        let lock_path = pi_settings_lock_path(&settings_path);
        fs::create_dir(&lock_path).expect("create stale settings lock");
        let recent = std::time::SystemTime::now() - std::time::Duration::from_secs(9);
        set_path_modified(&lock_path, recent);
        assert_eq!(
            pi_settings_lock_is_stale(&fs::metadata(&lock_path).expect("stat lock")),
            Some(false)
        );
        let stale = std::time::SystemTime::now() - std::time::Duration::from_secs(11);
        set_path_modified(&lock_path, stale);
        assert_eq!(
            pi_settings_lock_is_stale(&fs::metadata(&lock_path).expect("stat lock")),
            Some(true)
        );
        let environment = pi_test_environment(&fake_bin);
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("recover stale settings lock");
        assert_eq!(pi_skill_names(&skills), vec!["stale-skill"]);
        assert!(!lock_path.exists(), "stale lock is replaced and released");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_native_agent_dir_resolution_matches_make_pi_storage_paths() {
        let root = test_root("pi-agent-dir");
        let home = root.join("home");
        let state = root.join("state");
        let sdk = home.join(".pi/agent");
        let account_home = root.join("accounts/pi-work");
        let configured_abs = root.join("configured-agent");
        let env_agent = root.join("env-agent");

        assert_eq!(
            resolve_pi_native_agent_dir("pi", None, None, &home, &state, &sdk),
            sdk
        );
        assert_eq!(
            resolve_pi_native_agent_dir("pi", Some("relative-agent"), None, &home, &state, &sdk),
            PathBuf::from("relative-agent")
        );
        assert_eq!(
            resolve_pi_native_agent_dir(
                "pi",
                Some(&configured_abs.to_string_lossy()),
                None,
                &home,
                &state,
                &sdk
            ),
            configured_abs
        );

        let isolated_pi = pi_isolated_home_path(&state, "pi_work");
        assert!(isolated_pi.ends_with(pi_instance_home_scope("pi_work")));
        assert_eq!(
            resolve_pi_native_agent_dir(
                "pi_work",
                Some("relative-agent"),
                None,
                &home,
                &state,
                &sdk
            ),
            isolated_pi.join(".pi").join("agent")
        );
        let unlocked_env = vec![(
            "HOME".to_string(),
            account_home.to_string_lossy().to_string(),
        )];
        assert_eq!(
            resolve_pi_native_agent_dir(
                "pi_work",
                Some("~/pi-configured"),
                Some(&unlocked_env),
                &home,
                &state,
                &sdk
            ),
            account_home.join("pi-configured")
        );
        assert_eq!(
            resolve_pi_native_agent_dir("pi_work", None, Some(&unlocked_env), &home, &state, &sdk),
            account_home.join(".pi").join("agent")
        );
        let env_override = vec![(
            "PI_CODING_AGENT_DIR".to_string(),
            env_agent.to_string_lossy().to_string(),
        )];
        assert_eq!(
            resolve_pi_native_agent_dir("pi_work", None, Some(&env_override), &home, &state, &sdk),
            env_agent
        );
        assert_eq!(
            resolve_pi_native_agent_dir(
                "pi_work",
                Some(&configured_abs.to_string_lossy()),
                Some(&env_override),
                &home,
                &state,
                &sdk
            ),
            configured_abs
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolved_skill_agent_dir_matches_instance_option_precedence() {
        let pi = test_instance("pi", "pi", json!({"agentDir": "/instance-pi"}));
        assert_eq!(
            resolved_skill_agent_dir(&pi, "pi", None, Some("/payload")),
            Some("/instance-pi".to_string())
        );
        let pi_profile = test_instance("pi", "pi", json!({"profileDir": "/profile-pi"}));
        assert_eq!(
            resolved_skill_agent_dir(&pi_profile, "pi", Some("pi_work"), Some("/payload")),
            Some("/profile-pi".to_string())
        );

        let omp = test_instance("omp", "omp", json!({}));
        assert_eq!(
            resolved_skill_agent_dir(&omp, "omp", None, Some("/payload")),
            Some("/payload".to_string())
        );
        assert_eq!(
            resolved_skill_agent_dir(&omp, "omp", Some("omp"), Some("/payload")),
            None
        );
        let omp_instance = test_instance("omp", "omp_work", json!({"agentDir": "/instance-omp"}));
        assert_eq!(
            resolved_skill_agent_dir(&omp_instance, "omp", None, Some("/payload")),
            Some("/instance-omp".to_string())
        );
    }

    #[test]
    fn list_skills_context_merges_pi_native_and_omp_catalog_only() {
        let root = test_root("list-context");
        let home = root.join("home");
        let base = home.join(".synara");
        let state = base.join("userdata");
        let cwd = root.join("repo");
        let custom_pi_agent = root.join("custom-pi-agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&state).expect("create state");
        fs::create_dir_all(&custom_pi_agent).expect("create custom pi agent");
        fs::write(
            custom_pi_agent.join("settings.json"),
            r#"{"defaultProjectTrust":"always"}"#,
        )
        .expect("write custom pi settings");

        let native_pi_skill = custom_pi_agent
            .join("skills")
            .join("native-pi")
            .join("SKILL.md");
        write_test_skill(
            &custom_pi_agent.join("skills").join("native-pi"),
            "SKILL.md",
            "name: native-pi\ndescription: Native Pi skill",
        );
        let custom_shared = custom_pi_agent
            .join("skills")
            .join("shared")
            .join("SKILL.md");
        write_test_skill(
            &custom_pi_agent.join("skills").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: Custom Pi copy",
        );
        write_test_skill(
            &home.join(".pi").join("agent").join("skills").join("shared"),
            "SKILL.md",
            "name: shared\ndescription: Default Pi copy",
        );
        write_test_skill(
            &home
                .join(".pi")
                .join("agent")
                .join("skills")
                .join("default-pi"),
            "SKILL.md",
            "name: default-pi\ndescription: Default Pi skill",
        );
        write_test_skill(
            &cwd.join(".pi").join("skills").join("project-direct"),
            "SKILL.md",
            "name: project-direct\ndescription: Project Pi skill",
        );
        let project_md_direct = cwd.join(".pi").join("skills").join("direct.md");
        fs::write(
            &project_md_direct,
            "---\nname: project-md\ndescription: Project markdown\n---\n",
        )
        .expect("write project direct markdown");
        write_test_skill(
            &home
                .join(".omp")
                .join("agent")
                .join("skills")
                .join("omp-only"),
            "SKILL.md",
            "name: omp-only\ndescription: OMP skill",
        );
        let omp_md_direct = cwd.join(".omp").join("skills").join("direct-omp.md");
        fs::create_dir_all(omp_md_direct.parent().expect("omp parent")).expect("mkdir omp");
        fs::write(
            &omp_md_direct,
            "---\nname: direct-omp\ndescription: OMP markdown\n---\n",
        )
        .expect("write omp direct markdown");
        write_test_skill(
            &base.join("skills").join("portable"),
            "SKILL.md",
            "name: portable\ndescription: Synara portable",
        );
        write_test_skill(
            &base.join("skills").join("muted"),
            "SKILL.md",
            "name: Muted\ndescription: Disabled skill",
        );

        let settings = json!({
            "providers": {
                "pi": {
                    "enabled": true,
                    "agentDir": custom_pi_agent.to_string_lossy(),
                },
                "omp": {"enabled": true, "agentDir": ""},
            },
            "providerInstances": {},
            "skills": {"disabled": ["muted"]},
        });

        let pi = list_skills_with_context(
            &json!({"provider": "pi", "cwd": cwd.to_string_lossy()}),
            &settings,
            &home,
            &base,
            &state,
        )
        .expect("list pi skills");
        assert_eq!(pi["source"], json!("pi.sdk+synara.catalog"));
        assert_eq!(pi["cached"], json!(false));
        let pi_skills = pi["skills"].as_array().expect("skills array");
        let by_name = |name: &str| {
            pi_skills
                .iter()
                .find(|skill| skill["name"] == json!(name))
                .unwrap_or_else(|| panic!("missing skill {name}"))
        };
        assert_eq!(by_name("native-pi")["scope"], json!("auto"));
        assert_eq!(
            by_name("native-pi")["path"],
            json!(native_pi_skill.to_string_lossy())
        );
        assert_eq!(
            by_name("shared")["path"],
            json!(custom_shared.to_string_lossy())
        );
        assert_eq!(by_name("shared")["scope"], json!("auto"));
        assert_eq!(by_name("default-pi")["scope"], json!("pi"));
        assert_eq!(by_name("project-direct")["scope"], json!("auto"));
        assert_eq!(
            by_name("project-md")["path"],
            json!(project_md_direct.to_string_lossy())
        );
        assert_eq!(by_name("portable")["scope"], json!("synara"));
        assert!(
            !pi_skills
                .iter()
                .any(|skill| skill["name"] == json!("Muted"))
        );

        let omp = list_skills_with_context(
            &json!({"provider": "omp", "cwd": cwd.to_string_lossy()}),
            &settings,
            &home,
            &base,
            &state,
        )
        .expect("list omp skills");
        assert_eq!(omp["source"], json!("synara.catalog"));
        assert_eq!(omp["cached"], json!(false));
        let omp_skills = omp["skills"].as_array().expect("skills array");
        let omp_by_name = |name: &str| {
            omp_skills
                .iter()
                .find(|skill| skill["name"] == json!(name))
                .unwrap_or_else(|| panic!("missing omp skill {name}"))
        };
        assert_eq!(omp_by_name("omp-only")["scope"], json!("omp"));
        assert_eq!(omp_by_name("direct-omp")["scope"], json!("project"));
        assert_eq!(
            omp_by_name("direct-omp")["path"],
            json!(omp_md_direct.to_string_lossy())
        );
        assert!(
            omp_skills
                .iter()
                .all(|skill| skill["scope"] != json!("auto"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn pi_test_environment(fake_bin: &Path) -> Vec<(String, String)> {
        let mut environment = crate::provider_env::sanitized_provider_environment();
        environment.retain(|(key, _)| !key.eq_ignore_ascii_case("PI_OFFLINE"));
        environment.push(("PI_OFFLINE".to_string(), "0".to_string()));
        let separator = if cfg!(windows) { ";" } else { ":" };
        let existing = environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        environment.retain(|(key, _)| !key.eq_ignore_ascii_case("PATH"));
        environment.push((
            "PATH".to_string(),
            format!("{}{separator}{existing}", fake_bin.display()),
        ));
        environment
    }

    fn pi_environment_with_offline(
        environment: &[(String, String)],
        offline: bool,
    ) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = environment
            .iter()
            .filter(|(key, _)| !key.eq_ignore_ascii_case("PI_OFFLINE"))
            .cloned()
            .collect();
        out.push((
            "PI_OFFLINE".to_string(),
            if offline { "1" } else { "0" }.to_string(),
        ));
        out
    }

    fn write_fake_npm(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).expect("create fake bin");
        #[cfg(windows)]
        {
            let path = dir.join("fake-npm.cmd");
            let script = "@echo off\r\nset \"PREFIX=%~4\"\r\nif not exist \"%PREFIX%\\node_modules\\fake-pkg\\skills\\installed-skill\" mkdir \"%PREFIX%\\node_modules\\fake-pkg\\skills\\installed-skill\"\r\n> \"%PREFIX%\\node_modules\\fake-pkg\\package.json\" echo {\"name\":\"fake-pkg\",\"version\":\"1.2.0\",\"pi\":{\"skills\":[\"skills/installed-skill\"]}}\r\n> \"%PREFIX%\\node_modules\\fake-pkg\\skills\\installed-skill\\SKILL.md\" echo ---\r\n>> \"%PREFIX%\\node_modules\\fake-pkg\\skills\\installed-skill\\SKILL.md\" echo name: installed-skill\r\n>> \"%PREFIX%\\node_modules\\fake-pkg\\skills\\installed-skill\\SKILL.md\" echo description: Installed package skill\r\n>> \"%PREFIX%\\node_modules\\fake-pkg\\skills\\installed-skill\\SKILL.md\" echo ---\r\n>> \"%PREFIX%\\npm-calls.txt\" echo %~1 %~2 %~3 %~4\r\nexit /b 0\r\n";
            fs::write(&path, script).expect("write fake npm");
            path
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("fake-npm");
            let script = "#!/bin/sh\nprefix=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--prefix\" ]; then prefix=\"$arg\"; fi\n  prev=\"$arg\"\ndone\nif [ -z \"$prefix\" ]; then exit 2; fi\nmkdir -p \"$prefix/node_modules/fake-pkg/skills/installed-skill\"\nprintf '%s\\n' '{\"name\":\"fake-pkg\",\"version\":\"1.2.0\",\"pi\":{\"skills\":[\"skills/installed-skill\"]}}' > \"$prefix/node_modules/fake-pkg/package.json\"\nprintf '%s\\n' '---' 'name: installed-skill' 'description: Installed package skill' '---' > \"$prefix/node_modules/fake-pkg/skills/installed-skill/SKILL.md\"\nprintf '%s\\n' \"$*\" >> \"$prefix/npm-calls.txt\"\nexit 0\n";
            fs::write(&path, script).expect("write fake npm");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake npm");
            path
        }
    }

    fn write_fake_npm_with_global_root(dir: &Path, global_root: &Path) -> PathBuf {
        fs::create_dir_all(dir).expect("create fake bin");
        fs::write(
            dir.join("global-root.txt"),
            global_root.to_string_lossy().to_string(),
        )
        .expect("write global root");
        #[cfg(windows)]
        {
            let path = dir.join("fake-npm-global.cmd");
            let script = [
                "@echo off",
                "if \"%~1\"==\"root\" goto root_query",
                "goto install",
                ":root_query",
                "if not \"%~2\"==\"-g\" exit /b 1",
                ">> \"%~dp0npm-calls.txt\" echo %*",
                "type \"%~dp0global-root.txt\"",
                "exit /b 0",
                ":install",
                "set \"PREFIX=%~4\"",
                "if not exist \"%PREFIX%\\node_modules\\legacy-pkg\\skills\\legacy-skill\" mkdir \"%PREFIX%\\node_modules\\legacy-pkg\\skills\\legacy-skill\"",
                "> \"%PREFIX%\\node_modules\\legacy-pkg\\package.json\" echo {\"name\":\"legacy-pkg\",\"version\":\"1.0.0\",\"pi\":{\"skills\":[\"skills/legacy-skill\"]}}",
                "> \"%PREFIX%\\node_modules\\legacy-pkg\\skills\\legacy-skill\\SKILL.md\" echo ---",
                ">> \"%PREFIX%\\node_modules\\legacy-pkg\\skills\\legacy-skill\\SKILL.md\" echo name: legacy-skill",
                ">> \"%PREFIX%\\node_modules\\legacy-pkg\\skills\\legacy-skill\\SKILL.md\" echo description: Legacy global package skill",
                ">> \"%PREFIX%\\node_modules\\legacy-pkg\\skills\\legacy-skill\\SKILL.md\" echo ---",
                ">> \"%~dp0npm-calls.txt\" echo %*",
                "exit /b 0",
            ]
            .join("\r\n");
            fs::write(&path, script).expect("write fake global npm");
            path
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("fake-npm-global");
            let script = r#"#!/bin/sh
dir=$(dirname "$0")
if [ "$1" = "root" ] && [ "$2" = "-g" ]; then
  printf '%s\n' "$*" >> "$dir/npm-calls.txt"
  cat "$dir/global-root.txt"
  exit 0
fi
prefix=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--prefix" ]; then prefix="$arg"; fi
  prev="$arg"
done
if [ -z "$prefix" ]; then exit 2; fi
mkdir -p "$prefix/node_modules/legacy-pkg/skills/legacy-skill"
printf '%s\n' '{"name":"legacy-pkg","version":"1.0.0","pi":{"skills":["skills/legacy-skill"]}}' > "$prefix/node_modules/legacy-pkg/package.json"
printf '%s\n' '---' 'name: legacy-skill' 'description: Legacy global package skill' '---' > "$prefix/node_modules/legacy-pkg/skills/legacy-skill/SKILL.md"
printf '%s\n' "$*" >> "$dir/npm-calls.txt"
exit 0
"#;
            fs::write(&path, script).expect("write fake global npm");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("chmod fake global npm");
            path
        }
    }

    fn write_failing_npm(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).expect("create fake bin");
        #[cfg(windows)]
        {
            let path = dir.join("fake-npm-fail.cmd");
            fs::write(&path, "@echo off\r\necho install failed 1>&2\r\nexit /b 1\r\n")
                .expect("write failing npm");
            path
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("fake-npm-fail");
            fs::write(&path, "#!/bin/sh\necho install failed 1>&2\nexit 1\n")
                .expect("write failing npm");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("chmod failing npm");
            path
        }
    }

    fn write_fake_git(dir: &Path) -> PathBuf {
        fs::create_dir_all(dir).expect("create fake bin");
        #[cfg(windows)]
        {
            let path = dir.join("git.cmd");
            let script = "@echo off\r\nif not \"%~1\"==\"clone\" exit /b 1\r\nif not exist \"%~3\\skills\\git-cloned\" mkdir \"%~3\\skills\\git-cloned\"\r\n> \"%~3\\skills\\git-cloned\\SKILL.md\" echo ---\r\n>> \"%~3\\skills\\git-cloned\\SKILL.md\" echo name: git-cloned\r\n>> \"%~3\\skills\\git-cloned\\SKILL.md\" echo description: Git installed skill\r\n>> \"%~3\\skills\\git-cloned\\SKILL.md\" echo ---\r\nexit /b 0\r\n";
            fs::write(&path, script).expect("write fake git");
            path
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = dir.join("git");
            let script = "#!/bin/sh\nif [ \"$1\" != \"clone\" ]; then exit 1; fi\ntarget=\"$3\"\nmkdir -p \"$target/skills/git-cloned\"\nprintf '%s\\n' '---' 'name: git-cloned' 'description: Git installed skill' '---' > \"$target/skills/git-cloned/SKILL.md\"\nexit 0\n";
            fs::write(&path, script).expect("write fake git");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake git");
            path
        }
    }

    fn write_package_manifest(package_root: &Path, value: Value) {
        fs::create_dir_all(package_root).expect("create package root");
        fs::write(
            package_root.join("package.json"),
            value.to_string(),
        )
        .expect("write package manifest");
    }

    #[test]
    fn pi_package_source_parsing_and_semver_matching_follow_upstream() {
        match pi_parse_package_source("npm:@scope/tools@^1.2.0") {
            PiPackageSource::Npm(source) => {
                assert_eq!(source.spec, "@scope/tools@^1.2.0");
                assert_eq!(source.name, "@scope/tools");
                assert_eq!(source.range.as_deref(), Some("^1.2.0"));
            }
            other => panic!("unexpected source: {other:?}"),
        }
        match pi_parse_package_source("npm:demo-pkg@latest") {
            PiPackageSource::Npm(source) => {
                assert_eq!(source.name, "demo-pkg");
                assert!(source.range.is_none());
            }
            other => panic!("unexpected source: {other:?}"),
        }
        match pi_parse_package_source("git:https://github.com/acme/skills.git#main") {
            PiPackageSource::Git(source) => {
                assert_eq!(source.host, "github.com");
                assert_eq!(source.path, "acme/skills");
                assert_eq!(source.ref_.as_deref(), Some("main"));
            }
            other => panic!("unexpected source: {other:?}"),
        }
        match pi_parse_package_source("git:git@github.com:acme/skills@v1") {
            PiPackageSource::Git(source) => {
                assert_eq!(source.repo, "git@github.com:acme/skills");
                assert_eq!(source.host, "github.com");
                assert_eq!(source.path, "acme/skills");
                assert_eq!(source.ref_.as_deref(), Some("v1"));
            }
            other => panic!("unexpected source: {other:?}"),
        }
        assert!(pi_parse_git_url("git:https://github.com/acme/../../etc").is_none());
        assert!(pi_parse_git_url("git:https://github.com/only-one").is_none());

        assert!(pi_semver_satisfies("1.2.3", "^1.0.0"));
        assert!(!pi_semver_satisfies("2.0.0", "^1.0.0"));
        assert!(pi_semver_satisfies("1.2.3", "~1.2.0"));
        assert!(pi_semver_satisfies("1.2.3", ">=1.0.0 <2.0.0"));
        assert!(pi_semver_satisfies("1.2.3", "1"));
        assert!(!pi_semver_satisfies("1.2.4", "1.2.3"));
    }

    #[test]
    fn pi_package_skills_cover_filters_manifest_precedence_and_autoload_delta() {
        let root = test_root("pi-package-skills");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");

        let packages = json!([
            "npm:demo-pkg",
            {"source": "npm:filtered-pkg", "skills": ["filtered-keep"]},
            "npm:manifest-pkg",
            {"source": "npm:disabled-pkg", "skills": []},
            "npm:delta-pkg",
        ]);
        let global_settings = json!({
            "packages": packages,
            "skills": ["local-extra"],
        });
        fs::write(
            agent_dir.join("settings.json"),
            global_settings.to_string(),
        )
        .expect("write agent settings");
        write_test_skill(
            &agent_dir.join("local-extra").join("npm-auto"),
            "SKILL.md",
            "name: npm-auto\ndescription: Local copy wins",
        );

        let demo_root = agent_dir.join("npm/node_modules/demo-pkg");
        write_package_manifest(&demo_root, json!({"name": "demo-pkg", "version": "1.0.0"}));
        write_test_skill(
            &demo_root.join("skills/npm-auto"),
            "SKILL.md",
            "name: npm-auto\ndescription: Package copy loses",
        );
        write_test_skill(
            &demo_root.join("skills/npm-only"),
            "SKILL.md",
            "name: npm-only\ndescription: Package only skill",
        );

        let filtered_root = agent_dir.join("npm/node_modules/filtered-pkg");
        write_package_manifest(
            &filtered_root,
            json!({"name": "filtered-pkg", "version": "1.0.0"}),
        );
        write_test_skill(
            &filtered_root.join("skills/filtered-keep"),
            "SKILL.md",
            "name: filtered-keep\ndescription: Kept skill",
        );
        write_test_skill(
            &filtered_root.join("skills/filtered-drop"),
            "SKILL.md",
            "name: filtered-drop\ndescription: Dropped skill",
        );

        let manifest_root = agent_dir.join("npm/node_modules/manifest-pkg");
        write_package_manifest(
            &manifest_root,
            json!({
                "name": "manifest-pkg",
                "version": "1.0.0",
                "pi": {"skills": ["skills/manifest-skill"]}
            }),
        );
        write_test_skill(
            &manifest_root.join("skills/manifest-skill"),
            "SKILL.md",
            "name: manifest-skill\ndescription: Manifest skill",
        );
        write_test_skill(
            &manifest_root.join("skills/ignored-convention"),
            "SKILL.md",
            "name: ignored-convention\ndescription: Must not load",
        );

        let disabled_root = agent_dir.join("npm/node_modules/disabled-pkg");
        write_package_manifest(
            &disabled_root,
            json!({"name": "disabled-pkg", "version": "1.0.0"}),
        );
        write_test_skill(
            &disabled_root.join("skills/disabled-skill"),
            "SKILL.md",
            "name: disabled-skill\ndescription: Disabled skill",
        );

        let delta_root = agent_dir.join("npm/node_modules/delta-pkg");
        write_package_manifest(
            &delta_root,
            json!({"name": "delta-pkg", "version": "1.0.0"}),
        );
        write_test_skill(
            &delta_root.join("skills/default-on"),
            "SKILL.md",
            "name: default-on\ndescription: Disabled by delta",
        );
        write_test_skill(
            &delta_root.join("skills/default-off"),
            "SKILL.md",
            "name: default-off\ndescription: Enabled by delta",
        );

        let project_settings = json!({
            "packages": [
                {
                    "source": "npm:delta-pkg",
                    "autoload": false,
                    "skills": ["-skills/default-on", "+skills/default-off"]
                }
            ]
        });
        fs::create_dir_all(cwd.join(".pi")).expect("create project pi dir");
        fs::write(
            cwd.join(".pi").join("settings.json"),
            project_settings.to_string(),
        )
        .expect("write project settings");
        write_pi_trust(&agent_dir, &[(&cwd, true)]);

        let environment = pi_test_environment(&fake_bin);
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("discover package skills");
        assert_eq!(
            pi_skill_names(&skills),
            vec![
                "npm-auto",
                "default-off",
                "npm-only",
                "filtered-keep",
                "manifest-skill",
            ]
        );
        assert_eq!(pi_skill_by_name(&skills, "npm-auto")["scope"], json!("local"));
        assert_eq!(
            pi_skill_by_name(&skills, "filtered-keep")["scope"],
            json!("npm:filtered-pkg")
        );
        assert_eq!(
            pi_skill_by_name(&skills, "manifest-skill")["scope"],
            json!("npm:manifest-pkg")
        );
        assert_eq!(
            pi_skill_by_name(&skills, "default-off")["scope"],
            json!("npm:delta-pkg")
        );
        assert!(!skills.iter().any(|skill| skill["name"] == json!("default-on")));
        assert!(!skills.iter().any(|skill| skill["name"] == json!("disabled-skill")));
        assert!(!skills.iter().any(|skill| skill["name"] == json!("filtered-drop")));
        assert!(
            !skills
                .iter()
                .any(|skill| skill["name"] == json!("ignored-convention"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_npm_package_installs_into_agent_store_and_reuses_matching_version() {
        let root = test_root("pi-npm-install");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        let fake_npm = write_fake_npm(&fake_bin);
        let settings = json!({
            "packages": ["npm:fake-pkg@^1.0.0"],
            "npmCommand": [fake_npm.to_string_lossy()],
        });
        fs::write(agent_dir.join("settings.json"), settings.to_string())
            .expect("write agent settings");
        let environment = pi_test_environment(&fake_bin);

        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("install npm package");
        let installed = pi_skill_by_name(&skills, "installed-skill");
        assert_eq!(
            installed["scope"],
            json!("npm:fake-pkg@^1.0.0")
        );
        let package_root = agent_dir.join("npm/node_modules/fake-pkg");
        assert!(package_root.join("skills/installed-skill/SKILL.md").is_file());
        assert!(agent_dir.join("npm/package.json").is_file());
        assert!(agent_dir.join("npm/.gitignore").is_file());
        assert!(!home.join(".pi/agent/npm").exists());
        let calls_path = agent_dir.join("npm/npm-calls.txt");
        let calls = fs::read_to_string(&calls_path).expect("read npm calls");
        assert_eq!(calls.lines().count(), 1);
        assert!(calls.contains("--prefix"));

        let second = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("reuse installed npm package");
        assert!(pi_skill_names(&second).contains(&"installed-skill".to_string()));
        let calls = fs::read_to_string(&calls_path).expect("read npm calls");
        assert_eq!(calls.lines().count(), 1);

        fs::write(
            package_root.join("package.json"),
            json!({"name": "fake-pkg", "version": "0.9.0"}).to_string(),
        )
        .expect("write mismatched version");
        native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("reinstall mismatched npm package");
        let calls = fs::read_to_string(&calls_path).expect("read npm calls");
        assert_eq!(calls.lines().count(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_npm_package_offline_skips_missing_and_reads_installed() {
        let root = test_root("pi-npm-offline");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        let fake_npm = write_fake_npm(&fake_bin);
        let settings = json!({
            "packages": ["npm:fake-pkg@^1.0.0"],
            "npmCommand": [fake_npm.to_string_lossy()],
        });
        fs::write(agent_dir.join("settings.json"), settings.to_string())
            .expect("write agent settings");
        let environment = pi_environment_with_offline(
            &pi_test_environment(&fake_bin),
            true,
        );

        let missing = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("offline missing package is skipped");
        assert!(pi_skill_names(&missing).is_empty());
        assert!(!agent_dir.join("npm").exists());

        let package_root = agent_dir.join("npm/node_modules/fake-pkg");
        write_package_manifest(
            &package_root,
            json!({"name": "fake-pkg", "version": "1.0.0"}),
        );
        write_test_skill(
            &package_root.join("skills/offline-skill"),
            "SKILL.md",
            "name: offline-skill\ndescription: Installed offline",
        );
        let installed = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("offline installed package is read");
        assert_eq!(pi_skill_names(&installed), vec!["offline-skill"]);
        assert!(!agent_dir.join("npm/npm-calls.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_cloud_sync_markers_match_upstream_platforms() {
        let commands = pi_cloud_sync_marker_commands(Path::new("/tmp/pi-npm"));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(commands.len(), 2);
            assert!(commands.iter().any(|(program, args)| {
                program == "xattr"
                    && args.contains(&"com.dropbox.ignored".to_string())
                    && args.contains(&"1".to_string())
            }));
            assert!(commands.iter().any(|(program, args)| {
                program == "xattr"
                    && args.contains(&"com.apple.fileprovider.ignore#P".to_string())
            }));
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(commands.len(), 1);
            assert_eq!(
                commands[0].0, "setfattr",
                "linux cloud-sync marker uses setfattr"
            );
            assert!(commands[0]
                .1
                .contains(&"user.com.dropbox.ignored".to_string()));
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            assert!(commands.is_empty());
        }
    }

    #[test]
    fn pi_npm_user_package_reads_legacy_global_install_without_mutation() {
        let root = test_root("pi-npm-legacy-global");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");

        let global_root = root.join("global-node-modules");
        let legacy_package = global_root.join("legacy-pkg");
        write_package_manifest(
            &legacy_package,
            json!({
                "name": "legacy-pkg",
                "version": "1.0.0",
                "pi": {"skills": ["skills/legacy-skill"]}
            }),
        );
        write_test_skill(
            &legacy_package.join("skills/legacy-skill"),
            "SKILL.md",
            "name: legacy-skill\ndescription: Legacy global package skill",
        );
        let fake_npm = write_fake_npm_with_global_root(&fake_bin, &global_root);
        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": ["npm:legacy-pkg@^1.0.0"],
                "npmCommand": [fake_npm.to_string_lossy()],
            })
            .to_string(),
        )
        .expect("write agent settings");
        let environment = pi_test_environment(&fake_bin);

        let legacy = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("read legacy global package");
        assert_eq!(pi_skill_names(&legacy), vec!["legacy-skill"]);
        assert_eq!(
            pi_skill_by_name(&legacy, "legacy-skill")["path"],
            json!(
                legacy_package
                    .join("skills")
                    .join("legacy-skill")
                    .join("SKILL.md")
                    .to_string_lossy()
            )
        );
        assert!(!agent_dir.join("npm").exists());
        let calls = fs::read_to_string(fake_bin.join("npm-calls.txt")).unwrap_or_default();
        assert!(calls.contains("root -g"), "{calls}");
        assert!(!calls.contains("install"), "{calls}");

        let managed_package = agent_dir.join("npm/node_modules/legacy-pkg");
        write_package_manifest(
            &managed_package,
            json!({
                "name": "legacy-pkg",
                "version": "1.0.0",
                "pi": {"skills": ["skills/managed-skill"]}
            }),
        );
        write_test_skill(
            &managed_package.join("skills/managed-skill"),
            "SKILL.md",
            "name: managed-skill\ndescription: Managed package skill",
        );
        let managed = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("managed install shadows legacy global package");
        assert_eq!(pi_skill_names(&managed), vec!["managed-skill"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_npm_offline_reads_legacy_global_install_read_only() {
        let root = test_root("pi-npm-legacy-offline");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");

        let global_root = root.join("global-node-modules");
        let legacy_package = global_root.join("legacy-pkg");
        write_package_manifest(
            &legacy_package,
            json!({
                "name": "legacy-pkg",
                "version": "1.0.0",
                "pi": {"skills": ["skills/legacy-skill"]}
            }),
        );
        write_test_skill(
            &legacy_package.join("skills/legacy-skill"),
            "SKILL.md",
            "name: legacy-skill\ndescription: Legacy global package skill",
        );
        let fake_npm = write_fake_npm_with_global_root(&fake_bin, &global_root);
        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": ["npm:legacy-pkg@^1.0.0"],
                "npmCommand": [fake_npm.to_string_lossy()],
            })
            .to_string(),
        )
        .expect("write agent settings");
        let environment =
            pi_environment_with_offline(&pi_test_environment(&fake_bin), true);

        let installed = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("offline legacy global package is read");
        assert_eq!(pi_skill_names(&installed), vec!["legacy-skill"]);
        assert!(!agent_dir.join("npm").exists());
        let calls = fs::read_to_string(fake_bin.join("npm-calls.txt")).unwrap_or_default();
        assert!(calls.contains("root -g"), "{calls}");
        assert!(!calls.contains("install"), "{calls}");

        fs::write(
            legacy_package.join("package.json"),
            json!({
                "name": "legacy-pkg",
                "version": "0.9.0",
                "pi": {"skills": ["skills/legacy-skill"]}
            })
            .to_string(),
        )
        .expect("downgrade legacy package version");
        let skipped = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("offline version mismatch is skipped without installing");
        assert!(pi_skill_names(&skipped).is_empty());
        assert!(!agent_dir.join("npm").exists());
        let calls = fs::read_to_string(fake_bin.join("npm-calls.txt")).unwrap_or_default();
        assert!(!calls.contains("install"), "{calls}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_project_packages_do_not_use_legacy_global_npm_root() {
        let root = test_root("pi-npm-legacy-project-scope");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");

        let global_root = root.join("global-node-modules");
        let legacy_package = global_root.join("legacy-pkg");
        write_package_manifest(
            &legacy_package,
            json!({
                "name": "legacy-pkg",
                "version": "1.0.0",
                "pi": {"skills": ["skills/legacy-skill"]}
            }),
        );
        write_test_skill(
            &legacy_package.join("skills/legacy-skill"),
            "SKILL.md",
            "name: legacy-skill\ndescription: Legacy global package skill",
        );
        let fake_npm = write_fake_npm_with_global_root(&fake_bin, &global_root);
        fs::create_dir_all(cwd.join(".pi")).expect("create project pi dir");
        fs::write(
            cwd.join(".pi").join("settings.json"),
            json!({
                "packages": ["npm:legacy-pkg@^1.0.0"],
                "npmCommand": [fake_npm.to_string_lossy()],
            })
            .to_string(),
        )
        .expect("write project settings");
        write_pi_trust(&agent_dir, &[(&cwd, true)]);
        let environment =
            pi_environment_with_offline(&pi_test_environment(&fake_bin), true);

        let project = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("project scope does not consult the legacy global root");
        assert!(pi_skill_names(&project).is_empty());
        assert!(!cwd.join(".pi/npm").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_package_install_failure_surfaces_error() {
        let root = test_root("pi-npm-fail");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        let fail_npm = write_failing_npm(&fake_bin);
        let settings = json!({
            "packages": ["npm:fail-pkg"],
            "npmCommand": [fail_npm.to_string_lossy()],
        });
        fs::write(agent_dir.join("settings.json"), settings.to_string())
            .expect("write agent settings");
        let environment = pi_test_environment(&fake_bin);
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("failed npm install must surface an error");
        assert!(error.contains("failed with code 1"), "{error}");
        assert!(!agent_dir.join("npm/node_modules/fail-pkg").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_git_packages_read_installed_and_clone_missing_into_agent_store() {
        let root = test_root("pi-git-package");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        write_fake_git(&fake_bin);
        let environment = pi_test_environment(&fake_bin);

        let preinstalled_root = agent_dir.join("git/github.com/acme/git-skills");
        write_test_skill(
            &preinstalled_root.join("skills/preinstalled"),
            "SKILL.md",
            "name: preinstalled\ndescription: Preinstalled git skill",
        );
        fs::write(
            agent_dir.join("settings.json"),
            json!({"packages": ["git:https://github.com/acme/git-skills@main"]}).to_string(),
        )
        .expect("write preinstalled settings");
        let preinstalled = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("read preinstalled git package");
        assert_eq!(pi_skill_names(&preinstalled), vec!["preinstalled"]);
        assert_eq!(
            pi_skill_by_name(&preinstalled, "preinstalled")["scope"],
            json!("git:https://github.com/acme/git-skills@main")
        );

        fs::write(
            agent_dir.join("settings.json"),
            json!({"packages": ["git:https://github.com/acme/cloned-pkg"]}).to_string(),
        )
        .expect("write cloned settings");
        let cloned = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("clone missing git package");
        assert_eq!(pi_skill_names(&cloned), vec!["git-cloned"]);
        assert_eq!(
            pi_skill_by_name(&cloned, "git-cloned")["scope"],
            json!("git:https://github.com/acme/cloned-pkg")
        );
        let cloned_root = agent_dir.join("git/github.com/acme/cloned-pkg");
        assert!(cloned_root.join("skills/git-cloned/SKILL.md").is_file());
        assert!(agent_dir.join("git/.gitignore").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_project_packages_honor_trust_and_project_store() {
        let root = test_root("pi-project-package-trust");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");

        let user_root = agent_dir.join("npm/node_modules/user-pkg");
        write_package_manifest(
            &user_root,
            json!({"name": "user-pkg", "version": "1.0.0"}),
        );
        write_test_skill(
            &user_root.join("skills/user-skill"),
            "SKILL.md",
            "name: user-skill\ndescription: User package skill",
        );
        fs::write(
            agent_dir.join("settings.json"),
            json!({"packages": ["npm:user-pkg"]}).to_string(),
        )
        .expect("write user settings");

        let project_root = cwd
            .join(".pi")
            .join("npm")
            .join("node_modules")
            .join("project-pkg");
        write_package_manifest(
            &project_root,
            json!({"name": "project-pkg", "version": "1.0.0"}),
        );
        write_test_skill(
            &project_root.join("skills/project-skill"),
            "SKILL.md",
            "name: project-skill\ndescription: Project package skill",
        );
        fs::create_dir_all(cwd.join(".pi")).expect("create project pi dir");
        fs::write(
            cwd.join(".pi").join("settings.json"),
            json!({"packages": ["npm:project-pkg"]}).to_string(),
        )
        .expect("write project settings");

        let environment = pi_test_environment(&fake_bin);
        let untrusted = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("untrusted discovery");
        assert_eq!(pi_skill_names(&untrusted), vec!["user-skill"]);

        write_pi_trust(&agent_dir, &[(&cwd, true)]);
        let trusted = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("trusted discovery");
        assert_eq!(
            pi_skill_names(&trusted),
            vec!["project-skill", "user-skill"]
        );
        assert_eq!(
            pi_skill_by_name(&trusted, "project-skill")["scope"],
            json!("npm:project-pkg")
        );
        assert_eq!(
            pi_skill_by_name(&trusted, "project-skill")["path"],
            json!(
                project_root
                    .join("skills")
                    .join("project-skill")
                    .join("SKILL.md")
                    .to_string_lossy()
            )
        );

        write_pi_trust(&agent_dir, &[(&cwd, false)]);
        let denied = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("denied discovery");
        assert_eq!(pi_skill_names(&denied), vec!["user-skill"]);
        let _ = fs::remove_dir_all(&root);
    }

    fn test_file_url(path: &Path) -> String {
        let raw = pi_to_posix(&absolute_skill_path(path));
        let body = raw.strip_prefix('/').unwrap_or(&raw);
        let mut out = String::from("file:///");
        for byte in body.as_bytes() {
            match byte {
                b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'~'
                | b'/'
                | b':' => out.push(*byte as char),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    }

    #[test]
    fn pi_file_url_normalization_matches_pi_1_4_0_paths() {
        let home = Path::new("/home/tester");
        let normalized = |value: &str| pi_normalize_path_text(value, home, true);
        let path = |value: &str| normalized(value).expect("valid file URL");

        #[cfg(windows)]
        {
            assert_eq!(
                path("  file:///C:/Work/pkg%20one  "),
                r"C:\Work\pkg one".to_string()
            );
            assert_eq!(path("file:///c:/Work/pkg"), r"c:\Work\pkg".to_string());
            assert_eq!(path("file:///C|/Work/pkg"), r"C:\Work\pkg".to_string());
            assert_eq!(path("file:///C|/../Work/pkg"), r"C:\Work\pkg".to_string());
            assert_eq!(path("file:///C|"), "C:".to_string());
            assert_eq!(path("file:///w|/Work/pkg"), r"w:\Work\pkg".to_string());
            assert_eq!(
                normalized("file:///C|Work/pkg"),
                Err(PiPathError::InvalidFilePath(
                    "File URL path must be absolute"
                ))
            );
            assert_eq!(
                path("file:///C:/Work/%2e%2e/pkg"),
                r"C:\pkg".to_string()
            );
            assert_eq!(
                path("file:///C:/Work/pkg%2520one"),
                r"C:\Work\pkg%20one".to_string()
            );
            assert_eq!(
                path("file:///C:/W%C3%B6rk%20%E2%9C%93"),
                r"C:\Wörk ✓".to_string()
            );
            assert_eq!(path("file://localhost/C:/Work/pkg"), r"C:\Work\pkg".to_string());
            assert_eq!(path("file://LOCALHOST/C:/Work/pkg"), r"C:\Work\pkg".to_string());
            assert_eq!(path("file://%6cocalhost/C:/Work/pkg"), r"C:\Work\pkg".to_string());
            assert_eq!(path("file://server/share/pkg"), r"\\server\share\pkg".to_string());
            assert_eq!(path("file://./C:/Work/pkg"), r"\\.\C:\Work\pkg".to_string());
            assert_eq!(
                path("file://127.0.0.1/C:/Work/pkg"),
                r"\\127.0.0.1\C:\Work\pkg".to_string()
            );
            let encoded_slash = Err(PiPathError::InvalidFilePath(
                "File URL path must not include encoded \\ or / characters",
            ));
            assert_eq!(normalized("file:///C:/bad%2Fpath"), encoded_slash);
            assert_eq!(normalized("file:///C:/bad%2fpath"), encoded_slash);
            assert_eq!(normalized("file:///C:/bad%5Cpath"), encoded_slash);
            assert_eq!(normalized("file:///C:/bad%5cpath"), encoded_slash);
            assert_eq!(
                normalized("file:///C:/bad%ZZ"),
                Err(PiPathError::MalformedUri)
            );
            let absolute = Err(PiPathError::InvalidFilePath(
                "File URL path must be absolute",
            ));
            assert_eq!(normalized("file://"), absolute);
            assert_eq!(normalized("file:///"), absolute);
            assert_eq!(normalized("file:///relative/path"), absolute);
            assert_eq!(
                path("FILE:///C:/Work/pkg"),
                "FILE:///C:/Work/pkg".to_string()
            );
            assert_eq!(
                normalized("file://user@localhost/C:/Work/pkg"),
                Err(PiPathError::InvalidUrl)
            );
            assert_eq!(
                normalized("file://localhost:80/C:/Work/pkg"),
                Err(PiPathError::InvalidUrl)
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                path("  file:///tmp/pkg%20one  "),
                "/tmp/pkg one".to_string()
            );
            assert_eq!(
                path("file://localhost/tmp/pkg"),
                "/tmp/pkg".to_string()
            );
            assert_eq!(
                path("file://%6cocalhost/tmp/pkg"),
                "/tmp/pkg".to_string()
            );
            assert_eq!(
                path("file:///tmp/%2e%2e/pkg"),
                "/pkg".to_string()
            );
            assert_eq!(
                path("file:///tmp/a%5Cb"),
                "/tmp/a\\b".to_string()
            );
            assert_eq!(
                path("file:///tmp/W%C3%B6rk%20%E2%9C%93"),
                "/tmp/Wörk ✓".to_string()
            );
            let encoded_slash = Err(PiPathError::InvalidFilePath(
                "File URL path must not include encoded / characters",
            ));
            assert_eq!(normalized("file:///tmp/bad%2Fpath"), encoded_slash);
            assert_eq!(normalized("file:///tmp/bad%2fpath"), encoded_slash);
            assert_eq!(
                normalized("file://server/share/pkg"),
                Err(PiPathError::InvalidHost)
            );
            assert_eq!(
                normalized("file:///tmp/bad%ZZ"),
                Err(PiPathError::MalformedUri)
            );
            assert_eq!(
                path("FILE:///tmp/pkg"),
                "FILE:///tmp/pkg".to_string()
            );
            assert_eq!(
                normalized("file://user@localhost/tmp/pkg"),
                Err(PiPathError::InvalidUrl)
            );
            assert_eq!(
                normalized("file://localhost:80/tmp/pkg"),
                Err(PiPathError::InvalidUrl)
            );
        }
    }

    #[test]
    fn pi_file_url_package_sources_load_and_match_local_identity() {
        let root = test_root("pi-file-url-package");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        let package_root = root.join("local package");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");

        write_package_manifest(
            &package_root,
            json!({
                "name": "local-package",
                "version": "1.0.0",
                "pi": {"skills": ["skills/url-skill"]}
            }),
        );
        let skill_file = write_test_skill(
            &package_root.join("skills").join("url-skill"),
            "SKILL.md",
            "name: url-skill\ndescription: Loaded from a file URL",
        );
        let file_url = test_file_url(&package_root);
        assert!(
            file_url.contains("%20"),
            "fixture URL must percent-encode spaces"
        );

        let raw_identity = pi_package_identity(
            &package_root.to_string_lossy(),
            "user",
            &cwd,
            &agent_dir,
            &home,
            true,
        )
        .expect("resolve raw identity");
        let url_identity = pi_package_identity(&file_url, "user", &cwd, &agent_dir, &home, true)
            .expect("resolve url identity");
        assert_eq!(raw_identity, url_identity);
        assert!(url_identity.is_some());

        let environment = pi_test_environment(&fake_bin);
        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": [
                    format!("  {file_url}  "),
                    "missing-local-package"
                ],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write valid agent settings");

        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("load local package through file URL while skipping missing paths");
        assert_eq!(pi_skill_names(&skills), vec!["url-skill"]);
        assert_eq!(
            pi_skill_by_name(&skills, "url-skill")["path"],
            json!(skill_file.to_string_lossy())
        );

        let invalid_source = if cfg!(windows) {
            "file:///C:/bad%2Fpath".to_string()
        } else {
            "file:///tmp/bad%2Fpath".to_string()
        };
        let invalid_error = if cfg!(windows) {
            "File URL path must not include encoded \\ or / characters"
        } else {
            "File URL path must not include encoded / characters"
        };
        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": [invalid_source],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write invalid agent settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed file URL must fail package discovery");
        assert_eq!(error, invalid_error);

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": ["file:///bad%ZZ"],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write malformed percent-encoding settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed file URL percent encoding must fail package discovery");
        assert_eq!(error, "URI malformed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_file_url_errors_propagate_from_skill_entries_and_patterns() {
        let root = test_root("pi-file-url-skill-entries");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");
        write_test_skill(
            &agent_dir.join("local-extra").join("keep-skill"),
            "SKILL.md",
            "name: keep-skill\ndescription: Local skill",
        );

        let environment = pi_test_environment(&fake_bin);
        let invalid_source = if cfg!(windows) {
            "file:///C:/bad%2Fpath".to_string()
        } else {
            "file:///tmp/bad%2Fpath".to_string()
        };
        let invalid_error = if cfg!(windows) {
            "File URL path must not include encoded \\ or / characters"
        } else {
            "File URL path must not include encoded / characters"
        };

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "skills": ["missing-local-skill", "local-extra"],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write missing-path settings");
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("ordinary missing skill entries still skip");
        assert_eq!(pi_skill_names(&skills), vec!["keep-skill"]);

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "skills": ["local-extra", invalid_source],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write invalid skill settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed file URL skill entry must fail discovery");
        assert_eq!(error, invalid_error);

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "skills": ["local-extra", format!("!{invalid_source}")],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write invalid pattern settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed file URL pattern must fail discovery");
        assert_eq!(error, invalid_error);

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "skills": ["file:///bad%ZZ"],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write malformed percent settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed file URL percent encoding must fail discovery");
        assert_eq!(error, "URI malformed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_file_url_errors_propagate_from_prompt_theme_extension_settings() {
        let root = test_root("pi-resource-file-urls");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");
        fs::create_dir_all(agent_dir.join("prompts")).expect("create prompts dir");
        fs::write(agent_dir.join("prompts").join("note.md"), "Prompt body").expect("write prompt");
        fs::create_dir_all(agent_dir.join("themes")).expect("create themes dir");
        fs::write(agent_dir.join("themes").join("theme.json"), "{}").expect("write theme");
        fs::create_dir_all(agent_dir.join("extensions")).expect("create extensions dir");
        fs::write(agent_dir.join("extensions").join("ext.ts"), "").expect("write extension");

        let environment = pi_test_environment(&fake_bin);
        let invalid_source = if cfg!(windows) {
            "file:///C:/bad%2Fpath".to_string()
        } else {
            "file:///tmp/bad%2Fpath".to_string()
        };
        let invalid_error = if cfg!(windows) {
            "File URL path must not include encoded \\ or / characters"
        } else {
            "File URL path must not include encoded / characters"
        };

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "prompts": ["prompts/note.md"],
                "themes": ["themes/theme.json"],
                "extensions": ["extensions/ext.ts"],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write valid resource settings");
        let skills = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect("valid prompt, theme, and extension entries still load");
        assert!(pi_skill_names(&skills).is_empty());

        for key in ["prompts", "themes", "extensions"] {
            let mut settings = serde_json::Map::new();
            settings.insert(key.to_string(), json!([invalid_source]));
            settings.insert("defaultProjectTrust".to_string(), json!("always"));
            fs::write(
                agent_dir.join("settings.json"),
                Value::Object(settings).to_string(),
            )
            .expect("write invalid resource settings");
            let error = native_pi_skills_with_environment(
                &cwd.to_string_lossy(),
                &home,
                &agent_dir,
                &environment,
            )
            .expect_err("malformed resource entry must fail discovery");
            assert_eq!(error, invalid_error, "resource type {key}");
        }

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "prompts": ["prompts", format!("!{invalid_source}")],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write invalid prompt pattern settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed prompt pattern must fail discovery");
        assert_eq!(error, invalid_error);

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "prompts": [format!("!{invalid_source}")],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write invalid auto override settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed auto override pattern must fail discovery");
        assert_eq!(error, invalid_error);

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "themes": ["file:///bad%ZZ"],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write malformed percent settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed theme percent encoding must fail discovery");
        assert_eq!(error, "URI malformed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_file_url_errors_propagate_from_package_resource_paths() {
        let root = test_root("pi-package-resource-file-urls");
        let home = root.join("home");
        let agent_dir = root.join("agent");
        let cwd = root.join("repo");
        let fake_bin = root.join("bin");
        let package_root = root.join("local-package");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&agent_dir).expect("create agent");
        fs::create_dir_all(&cwd).expect("create cwd");
        fs::create_dir_all(&fake_bin).expect("create bin");
        write_package_manifest(
            &package_root,
            json!({"name": "local-package", "version": "1.0.0"}),
        );
        fs::create_dir_all(package_root.join("prompts")).expect("create package prompts dir");
        fs::write(package_root.join("prompts").join("hello.md"), "Prompt")
            .expect("write package prompt");
        fs::create_dir_all(package_root.join("themes")).expect("create package themes dir");
        fs::write(package_root.join("themes").join("theme.json"), "{}")
            .expect("write package theme");
        fs::create_dir_all(package_root.join("extensions")).expect("create package extensions dir");
        fs::write(package_root.join("extensions").join("ext.ts"), "")
            .expect("write package extension");

        let environment = pi_test_environment(&fake_bin);
        let invalid_source = if cfg!(windows) {
            "file:///C:/bad%2Fpath".to_string()
        } else {
            "file:///tmp/bad%2Fpath".to_string()
        };
        let invalid_error = if cfg!(windows) {
            "File URL path must not include encoded \\ or / characters"
        } else {
            "File URL path must not include encoded / characters"
        };

        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": [{
                    "source": package_root.to_string_lossy(),
                    "prompts": [format!("!{invalid_source}")]
                }],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write package filter settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed package prompt filter must fail discovery");
        assert_eq!(error, invalid_error);

        write_package_manifest(
            &package_root,
            json!({
                "name": "local-package",
                "version": "1.0.0",
                "pi": {"prompts": ["prompts/hello.md", format!("!{invalid_source}")]}
            }),
        );
        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": [package_root.to_string_lossy()],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write manifest package settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed package manifest pattern must fail discovery");
        assert_eq!(error, invalid_error);

        write_package_manifest(
            &package_root,
            json!({"name": "local-package", "version": "1.0.0"}),
        );
        fs::write(
            agent_dir.join("settings.json"),
            json!({
                "packages": [{
                    "source": package_root.to_string_lossy(),
                    "themes": ["file:///bad%ZZ"]
                }],
                "defaultProjectTrust": "always"
            })
            .to_string(),
        )
        .expect("write malformed package theme filter settings");
        let error = native_pi_skills_with_environment(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir,
            &environment,
        )
        .expect_err("malformed package theme filter must fail discovery");
        assert_eq!(error, "URI malformed");
        let _ = fs::remove_dir_all(&root);
    }
}
