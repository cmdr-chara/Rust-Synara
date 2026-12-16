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

fn pi_normalize_path_text(input: &str, home_dir: &Path, trim: bool) -> String {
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
            return home_dir.to_string_lossy().into_owned();
        }
        return home_dir.join(rest).to_string_lossy().into_owned();
    }
    value
}

fn pi_resolve_path(input: &str, base_dir: &Path, home_dir: &Path, trim: bool) -> PathBuf {
    let normalized = pi_normalize_path_text(input, home_dir, trim);
    let candidate = PathBuf::from(&normalized);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        base_dir.join(candidate)
    };
    pi_lexical_normalize(&joined)
}

fn pi_pattern_posix(pattern: &str, home_dir: &Path) -> String {
    let normalized = pi_normalize_path_text(pattern, home_dir, false);
    if cfg!(windows) {
        normalized.replace('\\', "/")
    } else {
        normalized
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
) -> bool {
    if patterns.is_empty() {
        return false;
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
    patterns.iter().any(|pattern| {
        let normalized = pi_pattern_posix(pattern, home_dir);
        pi_minimatch(&rel, &normalized)
            || pi_minimatch(&name, &normalized)
            || pi_minimatch(&file_posix, &normalized)
            || (is_skill_file
                && (pi_minimatch(&parent_rel, &normalized)
                    || pi_minimatch(&parent_name, &normalized)
                    || pi_minimatch(&parent_posix, &normalized)))
    })
}

fn pi_normalize_exact_pattern(pattern: &str, home_dir: &Path) -> String {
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
) -> bool {
    if patterns.is_empty() {
        return false;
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
    patterns.iter().any(|pattern| {
        let normalized = pi_normalize_exact_pattern(pattern, home_dir);
        normalized == rel
            || normalized == file_posix
            || (is_skill_file
                && (normalized == parent_rel || normalized == parent_posix))
    })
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
) -> HashSet<PathBuf> {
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
        all_files
            .iter()
            .filter(|file| pi_matches_any_pattern(file, &includes, base_dir, home_dir))
            .cloned()
            .collect()
    };
    if !excludes.is_empty() {
        result.retain(|file| !pi_matches_any_pattern(file, &excludes, base_dir, home_dir));
    }
    if !force_includes.is_empty() {
        for file in all_files {
            if !result.contains(file)
                && pi_matches_any_exact_pattern(file, &force_includes, base_dir, home_dir)
            {
                result.push(file.clone());
            }
        }
    }
    if !force_excludes.is_empty() {
        result.retain(|file| {
            !pi_matches_any_exact_pattern(file, &force_excludes, base_dir, home_dir)
        });
    }
    result.into_iter().collect()
}

fn pi_is_enabled_by_overrides(
    file_path: &Path,
    entries: &[String],
    base_dir: &Path,
    home_dir: &Path,
) -> bool {
    let (excludes, force_includes, force_excludes) = pi_overrides(entries);
    let mut enabled = true;
    if !excludes.is_empty() && pi_matches_any_pattern(file_path, &excludes, base_dir, home_dir) {
        enabled = false;
    }
    if !force_includes.is_empty()
        && pi_matches_any_exact_pattern(file_path, &force_includes, base_dir, home_dir)
    {
        enabled = true;
    }
    if !force_excludes.is_empty()
        && pi_matches_any_exact_pattern(file_path, &force_excludes, base_dir, home_dir)
    {
        enabled = false;
    }
    enabled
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

fn pi_settings_record(path: &Path) -> Option<serde_json::Map<String, Value>> {
    let raw = fs::read_to_string(path).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut value: Value = serde_json::from_str(raw).ok()?;
    pi_migrate_settings(&mut value);
    value.as_object().cloned()
}

fn pi_settings_skill_entries(record: Option<&serde_json::Map<String, Value>>) -> Vec<String> {
    record
        .and_then(|settings| settings.get("skills"))
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn pi_trust_store_decision(agent_dir: &Path, cwd: &str) -> Option<bool> {
    let trust_path = pi_lexical_normalize(&absolute_skill_path(agent_dir)).join("trust.json");
    let raw = fs::read_to_string(&trust_path).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: Value = serde_json::from_str(raw).ok()?;
    let record = value.as_object()?;
    let mut decisions: HashMap<String, bool> = HashMap::new();
    for (key, decision) in record {
        match decision {
            Value::Bool(flag) => {
                decisions.insert(pi_trust_key(Path::new(key)), *flag);
            }
            Value::Null => {}
            _ => return None,
        }
    }
    let mut current = pi_canonical_path(Path::new(cwd));
    loop {
        if let Some(decision) = decisions.get(&pi_trust_key(&current)) {
            return Some(*decision);
        }
        let parent = match current.parent() {
            Some(parent) if parent != current => parent.to_path_buf(),
            _ => return None,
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

fn resolve_pi_project_trusted(cwd: &str, home_dir: &Path, agent_dir: &Path) -> bool {
    if !pi_has_trust_requiring_project_resources(cwd, home_dir) {
        return true;
    }
    if let Some(decision) = pi_trust_store_decision(agent_dir, cwd) {
        return decision;
    }
    let settings = pi_settings_record(
        &pi_lexical_normalize(&absolute_skill_path(agent_dir)).join("settings.json"),
    );
    match settings
        .as_ref()
        .and_then(|record| record.get("defaultProjectTrust"))
        .and_then(Value::as_str)
    {
        Some("always") => true,
        _ => false,
    }
}

fn collect_pi_skill_files_in(dir: &Path, root: &Path, mode: PiSkillMode, out: &mut Vec<PathBuf>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = read_dir.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in &entries {
        if entry.file_name().to_string_lossy() == "SKILL.md" {
            let full = dir.join(entry.file_name());
            if fs::metadata(&full)
                .map(|meta| meta.is_file())
                .unwrap_or(false)
            {
                out.push(full);
                return;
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
        if metadata.is_file() {
            if name_text.ends_with(".md")
                && ((mode == PiSkillMode::Pi && dir == root)
                    || (mode == PiSkillMode::Agents && dir != root))
            {
                out.push(full);
            }
            continue;
        }
        if metadata.is_dir() {
            collect_pi_skill_files_in(&full, root, mode, out);
        }
    }
}

fn collect_pi_skill_files(root: &Path, mode: PiSkillMode) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_pi_skill_files_in(root, root, mode, &mut out);
    out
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
    source: &'static str,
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

    fn add(&mut self, path: PathBuf, source: &'static str, rank: i32, enabled: bool) {
        if !self.seen_paths.insert(path.clone()) {
            return;
        }
        self.resources.push(PiSkillResource {
            path,
            source,
            rank,
            enabled,
        });
    }
}

fn pi_add_local_skill_resources(
    accumulator: &mut PiSkillAccumulator,
    entries: &[String],
    base_dir: &Path,
    home_dir: &Path,
    rank: i32,
) {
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
        let resolved = pi_resolve_path(entry, base_dir, home_dir, true);
        let Ok(metadata) = fs::metadata(&resolved) else {
            continue;
        };
        if metadata.is_file() {
            all_files.push(resolved);
        } else if metadata.is_dir() {
            all_files.extend(collect_pi_skill_files(&resolved, PiSkillMode::Pi));
        }
    }
    let enabled = pi_apply_patterns(&all_files, &patterns, base_dir, home_dir);
    for file in all_files {
        let is_enabled = enabled.contains(&file);
        accumulator.add(file, "local", rank, is_enabled);
    }
}

fn pi_skill_resources(
    cwd: &str,
    home_dir: &Path,
    agent_dir: &Path,
    project_trusted: bool,
) -> Vec<PiSkillResource> {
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
    let global_entries = pi_settings_skill_entries(global_settings.as_ref());
    let project_entries = pi_settings_skill_entries(project_settings.as_ref());

    let mut accumulator = PiSkillAccumulator::new();
    if project_trusted {
        pi_add_local_skill_resources(
            &mut accumulator,
            &project_entries,
            &project_base,
            &home_path,
            0,
        );
    }
    pi_add_local_skill_resources(
        &mut accumulator,
        &global_entries,
        &global_base,
        &home_path,
        2,
    );
    for root in pi_auto_skill_roots(&cwd_path, &home_path, &agent_path, project_trusted) {
        let overrides = if root.scope == "project" {
            &project_entries
        } else {
            &global_entries
        };
        for file in collect_pi_skill_files(&root.path, root.mode) {
            let enabled =
                pi_is_enabled_by_overrides(&file, overrides, &root.base_dir, &home_path);
            accumulator.add(file, "auto", root.rank, enabled);
        }
    }

    let mut resources = accumulator.resources;
    resources.sort_by_key(|resource| resource.rank);
    let mut seen = HashSet::new();
    resources.retain(|resource| seen.insert(pi_trust_key(&resource.path)));
    resources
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

fn native_pi_skills(cwd: &str, home_dir: &Path, agent_dir: &Path) -> Vec<Value> {
    let project_trusted = resolve_pi_project_trusted(cwd, home_dir, agent_dir);
    let resources = pi_skill_resources(cwd, home_dir, agent_dir, project_trusted);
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
            let Some(descriptor) = read_pi_skill_descriptor(&file, resource.source) else {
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
    out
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
        native = native_pi_skills(&cwd, home, &effective_agent_dir);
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
            record.insert(pi_trust_key(path), Value::Bool(*trusted));
        }
        fs::create_dir_all(agent_dir).expect("create agent dir");
        fs::write(
            agent_dir.join("trust.json"),
            Value::Object(record).to_string(),
        )
        .expect("write pi trust store");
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

        assert!(!resolve_pi_project_trusted(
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
        assert!(resolve_pi_project_trusted(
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
        assert!(resolve_pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        write_pi_trust(&agent_dir, &[(&root, true), (&cwd, false)]);
        assert!(!resolve_pi_project_trusted(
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
        assert!(resolve_pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        fs::write(
            agent_dir.join("settings.json"),
            json!({"defaultProjectTrust": "never", "skills": ["user-extra"]}).to_string(),
        )
        .expect("write never trust settings");
        assert!(!resolve_pi_project_trusted(
            &cwd.to_string_lossy(),
            &home,
            &agent_dir
        ));
        fs::write(
            agent_dir.join("settings.json"),
            json!({"defaultProjectTrust": "ask", "skills": ["user-extra"]}).to_string(),
        )
        .expect("write ask trust settings");
        assert!(!resolve_pi_project_trusted(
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
        assert!(resolve_pi_project_trusted(
            &bare.to_string_lossy(),
            &home,
            &agent_dir
        ));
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
}
