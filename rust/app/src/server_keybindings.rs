//! `server.upsertKeybinding` / `server.editKeybindings` — user shortcut rules
//! persisted in `<state_dir>/keybindings.json`, resolved through the
//! `keybindingrules-rs` port (shortcut + when-expression compile).

use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::LazyLock;

use crate::todo::{WsErr, state_dir};
use keybindingrules_rs::port as kb;
use tokio::sync::broadcast;

fn err(msg: impl Into<String>) -> WsErr {
    WsErr(msg.into(), Some("KEYBINDINGS"))
}

const MAX_EDITS: usize = 256;
const MAX_KEYBINDINGS_COUNT: usize = 256;
const STATIC_COMMANDS: &[&str] = &[
    "sidebar.toggle",
    "sidebar.search",
    "sidebar.activity",
    "sidebar.addProject",
    "sidebar.importThread",
    "space.previous",
    "space.next",
    "space.jump.1",
    "space.jump.2",
    "space.jump.3",
    "space.jump.4",
    "space.jump.5",
    "space.jump.6",
    "space.jump.7",
    "space.jump.8",
    "space.jump.9",
    "terminal.toggle",
    "terminal.split",
    "terminal.splitRight",
    "terminal.splitLeft",
    "terminal.splitDown",
    "terminal.splitUp",
    "terminal.new",
    "terminal.close",
    "terminal.workspace.newFullWidth",
    "terminal.workspace.closeActive",
    "terminal.workspace.terminal",
    "terminal.workspace.chat",
    "browser.toggle",
    "device.toggle",
    "rightDock.toggle",
    "rightDock.terminal",
    "quickChat.toggle",
    "diff.toggle",
    "diff.change.next",
    "diff.change.previous",
    "composer.focus.toggle",
    "chat.find",
    "modelPicker.toggle",
    "model.next",
    "model.previous",
    "model.effort.next",
    "traitsPicker.toggle",
    "settings.usage",
    "chat.new",
    "chat.newLatestProject",
    "chat.newChat",
    "chat.newLocal",
    "chat.newTerminal",
    "chat.newClaude",
    "chat.newCodex",
    "chat.newCursor",
    "chat.split",
    "sidechat.toggle",
    "view.recent.next",
    "view.recent.previous",
    "thread.jump.1",
    "thread.jump.2",
    "thread.jump.3",
    "thread.jump.4",
    "thread.jump.5",
    "thread.jump.6",
    "thread.jump.7",
    "thread.jump.8",
    "thread.jump.9",
    "thread.copyId",
    "thread.archive",
    "thread.snooze",
    "thread.markUnread",
    "chat.visible.next",
    "chat.visible.previous",
    "chat.attention.next",
    "threadTab.next",
    "threadTab.previous",
    "threadTab.close",
    "threadTab.jump.1",
    "threadTab.jump.2",
    "threadTab.jump.3",
    "threadTab.jump.4",
    "threadTab.jump.5",
    "threadTab.jump.6",
    "threadTab.jump.7",
    "threadTab.jump.8",
    "threadTab.jump.9",
    "editor.openFavorite",
    "editor.file.save",
    "editor.commands",
    "editor.rename",
    "editor.goToDefinition",
    "editor.findReferences",
    "editor.goToSymbol",
    "editor.goToLine",
    "editor.problems",
    "editor.quickFix",
    "editor.debug.start",
    "editor.debug.stop",
    "editor.debug.toggleBreakpoint",
    "editor.debug.stepOver",
    "editor.debug.stepInto",
    "editor.debug.stepOut",
    "git.commitAndPush",
    "search.files",
    "search.content",
];

const DEFAULT_RULES_JSON: &str = include_str!("default_keybindings.json");

static KEYBINDING_CHANGES: LazyLock<broadcast::Sender<()>> = LazyLock::new(|| {
    let (tx, _) = broadcast::channel(16);
    tx
});
static KEYBINDING_WATCHER_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn subscribe_changes() -> broadcast::Receiver<()> {
    KEYBINDING_CHANGES.subscribe()
}

fn notify_changed() {
    let _ = KEYBINDING_CHANGES.send(());
}

/// Poll the keybindings file as the native backend's filesystem watcher.
/// Polling intentionally mirrors the other compatibility streams in this
/// backend; editors that replace the file atomically are still observed
/// because content, not metadata, is compared.
pub fn start_watcher() {
    if KEYBINDING_WATCHER_STARTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        let path = rules_path();
        let mut last = std::fs::read(&path).ok();
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let current = std::fs::read(&path).ok();
            if current != last {
                last = current;
                notify_changed();
            }
        }
    });
}

fn rules_path() -> PathBuf {
    PathBuf::from(state_dir()).join("keybindings.json")
}

fn default_rules() -> Vec<Value> {
    serde_json::from_str(DEFAULT_RULES_JSON).unwrap_or_default()
}

#[derive(Default)]
struct CustomKeybindingsConfig {
    rules: Vec<Value>,
    invalid_entries: Vec<(usize, Value)>,
    malformed: Option<String>,
    migrated_legacy_count: usize,
    migrated_default_count: usize,
    migrated_shape: bool,
}

fn command_of(entry: &Value) -> Option<&str> {
    entry.get("command").and_then(Value::as_str)
}

fn retired_legacy_command(command: &str) -> bool {
    if command == "chat.newGemini" {
        return true;
    }
    let unprefixed = command.strip_prefix("composer.").unwrap_or(command);
    unprefixed
        .strip_prefix("modelPicker.jump.")
        .is_some_and(|digit| digit.len() == 1 && digit.bytes().all(|b| (b'1'..=b'9').contains(&b)))
}

fn normalize_legacy_command(entry: &Value) -> (Value, bool) {
    let Some(command) = command_of(entry) else {
        return (entry.clone(), false);
    };
    let replacement = match command {
        "commandPalette.toggle" => Some("sidebar.search"),
        "composer.effortPicker.toggle" | "effortPicker.toggle" | "reasoningPicker.toggle" => {
            Some("traitsPicker.toggle")
        }
        "composer.modelPicker.toggle" => Some("modelPicker.toggle"),
        "thread.previous" => Some("chat.visible.previous"),
        "thread.next" => Some("chat.visible.next"),
        _ => None,
    };
    let Some(replacement) = replacement else {
        return (entry.clone(), false);
    };
    let mut migrated = entry.clone();
    if let Some(object) = migrated.as_object_mut() {
        object.insert("command".into(), json!(replacement));
    }
    (migrated, true)
}

fn json_shape_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
    }
}

/// Tolerated historical top-level shapes are read as their canonical array
/// contents and marked for a startup rewrite. Other non-array JSON is malformed.
fn decode_raw_entries(raw: &str) -> Result<(Vec<Value>, bool), String> {
    if raw.trim().is_empty() {
        return Ok((Vec::new(), true));
    }
    let parsed: Value =
        serde_json::from_str(raw).map_err(|error| format!("expected JSON array ({error})"))?;
    if let Value::Array(entries) = parsed {
        return Ok((entries, false));
    }
    if parsed.is_null() {
        return Ok((Vec::new(), true));
    }
    if let Some(object) = parsed.as_object() {
        if let Some(entries) = object.get("keybindings").and_then(Value::as_array) {
            return Ok((entries.clone(), true));
        }
        if object.is_empty() {
            return Ok((Vec::new(), true));
        }
        if object.get("key").and_then(Value::as_str).is_some()
            && object.get("command").and_then(Value::as_str).is_some()
        {
            return Ok((vec![parsed.clone()], true));
        }
    }
    Err(format!(
        "expected JSON array, got {}",
        json_shape_name(&parsed)
    ))
}

fn with_rule_key(rule: &Value, key: &str) -> Value {
    let mut next = rule.clone();
    if let Some(object) = next.as_object_mut() {
        object.insert("key".into(), json!(key));
    }
    next
}

fn with_rule_when(rule: &Value, when: &str) -> Value {
    let mut next = rule.clone();
    if let Some(object) = next.as_object_mut() {
        object.insert("when".into(), json!(when));
    }
    next
}

fn without_rule_when(rule: &Value) -> Value {
    let mut next = rule.clone();
    if let Some(object) = next.as_object_mut() {
        object.remove("when");
    }
    next
}

fn migrate_exact_default_shape(rule: &Value) -> (Value, bool) {
    let command = command_of(rule).unwrap_or_default();
    let key = rule.get("key").and_then(Value::as_str).unwrap_or_default();
    let when = rule.get("when").and_then(Value::as_str);
    let tab_arrow = match command {
        "threadTab.next" => Some("arrowright"),
        "threadTab.previous" => Some("arrowleft"),
        _ => None,
    };
    if let Some(arrow) = tab_arrow {
        if key == format!("mod+alt+{arrow}") && when == Some("isMac") {
            return (with_rule_key(rule, &format!("mod+ctrl+{arrow}")), true);
        }
    }
    let recent_key = match command {
        "view.recent.next" => Some("ctrl+tab"),
        "view.recent.previous" => Some("ctrl+shift+tab"),
        _ => None,
    };
    if recent_key == Some(key) && when == Some("!terminalFocus") {
        return (without_rule_when(rule), true);
    }
    (rule.clone(), false)
}

fn sidebar_search_default_rules() -> Vec<Value> {
    default_rules()
        .into_iter()
        .filter(|rule| command_of(rule) == Some("sidebar.search"))
        .collect()
}

fn creation_command_with_terminal_escape(command: &str) -> bool {
    matches!(
        command,
        "chat.new"
            | "chat.newLatestProject"
            | "chat.newChat"
            | "chat.newLocal"
            | "chat.newTerminal"
            | "chat.newClaude"
            | "chat.newCodex"
            | "chat.newCursor"
            | "chat.split"
    )
}

fn dedupe_migrated_rules_keep_later(rules: &[Value]) -> Vec<Value> {
    let identities: Vec<Option<String>> = rules
        .iter()
        .map(|rule| rule_identity(rule).ok().flatten())
        .collect();
    let mut out = Vec::new();
    for (index, rule) in rules.iter().enumerate() {
        let duplicate_later = identities[index].as_ref().is_some_and(|identity| {
            identities[index + 1..]
                .iter()
                .flatten()
                .any(|later| later == identity)
        });
        if !duplicate_later {
            out.push(rule.clone());
        }
    }
    out
}

/// Rewrite only exact shapes shipped by older releases. Custom keys and custom
/// guards deliberately keep their precedence.
fn migrate_outdated_default_rules(rules: &[Value]) -> (Vec<Value>, usize) {
    let mut migrated_count = 0;
    let mut expanded = Vec::new();
    for original in rules {
        let (rule, migrated) = migrate_exact_default_shape(original);
        if migrated {
            migrated_count += 1;
        }
        let is_old_sidebar_search = command_of(&rule) == Some("sidebar.search")
            && rule.get("key").and_then(Value::as_str) == Some("mod+k")
            && rule.get("when").is_none();
        if is_old_sidebar_search {
            migrated_count += 1;
            expanded.extend(sidebar_search_default_rules());
        } else {
            expanded.push(rule);
        }
    }

    let mut relaxed = Vec::new();
    for rule in expanded {
        if command_of(&rule).is_some_and(creation_command_with_terminal_escape)
            && rule.get("when").and_then(Value::as_str) == Some("!terminalFocus")
        {
            migrated_count += 1;
            relaxed.push(with_rule_when(&rule, "!terminalFocus || isMac"));
        } else {
            relaxed.push(rule);
        }
    }

    let mut numbered = Vec::new();
    for rule in relaxed {
        let command = command_of(&rule).unwrap_or_default();
        let key = rule.get("key").and_then(Value::as_str).unwrap_or_default();
        let when = rule.get("when").and_then(Value::as_str);
        if when == Some("terminalWorkspaceOpen") {
            let replacement = match (command, key) {
                ("terminal.workspace.terminal", "mod+1") => Some("ctrl+1"),
                ("terminal.workspace.chat", "mod+2") => Some("ctrl+2"),
                _ => None,
            };
            if let Some(replacement) = replacement {
                migrated_count += 1;
                numbered.push(with_rule_key(&rule, replacement));
                continue;
            }
        }
        if let Some(digit) = command.strip_prefix("thread.jump.") {
            if digit.len() == 1
                && digit.bytes().all(|b| (b'1'..=b'9').contains(&b))
                && key == format!("mod+{digit}")
                && when == Some("!terminalFocus && !terminalWorkspaceOpen")
            {
                migrated_count += 1;
                numbered.push(with_rule_when(
                    &rule,
                    "(!terminalFocus && !terminalWorkspaceOpen) || isMac",
                ));
                continue;
            }
        }
        numbered.push(rule);
    }

    migrated_count += migrate_save_chord(&mut numbered);
    (dedupe_migrated_rules_keep_later(&numbered), migrated_count)
}

fn overlaps_save(rule: &Value) -> bool {
    let Ok(shortcut) = kb::parse_keybinding_shortcut(rule["key"].clone()) else {
        return false;
    };
    let ctrl = shortcut["ctrlKey"] == true;
    let meta = shortcut["metaKey"] == true;
    shortcut["key"] == "s" && shortcut["altKey"] != true && shortcut["shiftKey"] != true
        && !(ctrl && meta) && (ctrl || meta || shortcut["modKey"] == true)
}

fn migrate_save_chord(rules: &mut Vec<Value>) -> usize {
    let mut saves = rules.iter().enumerate().filter(|(_, r)| r["command"] == "editor.file.save");
    let Some((index, save)) = saves.next() else { return 0 };
    if saves.next().is_some() || save["key"] != "mod+s" || save["when"] != "!terminalFocus" {
        return 0;
    }
    let mut sidebar = rules.iter().filter(|r| r["command"] == "sidebar.toggle");
    let add_sidebar = sidebar.next().is_some_and(|r| r["key"] == "mod+b" && r["when"] == "!terminalFocus")
        && sidebar.next().is_none() && rules.len() < MAX_KEYBINDINGS_COUNT
        && !rules.iter().enumerate().any(|(i, r)| i != index && overlaps_save(r));
    rules[index]["when"] = json!("editorFocus");
    if add_sidebar {
        rules.insert(index, json!({"key":"mod+s","command":"sidebar.toggle","when":"!editorFocus && (!terminalFocus || isMac)"}));
    }
    1 + usize::from(add_sidebar)
}

fn load_custom_config() -> CustomKeybindingsConfig {
    let Ok(raw) = std::fs::read_to_string(rules_path()) else {
        return CustomKeybindingsConfig::default();
    };
    let (entries, migrated_shape) = match decode_raw_entries(&raw) {
        Ok(decoded) => decoded,
        Err(detail) => {
            return CustomKeybindingsConfig {
                malformed: Some(detail),
                ..Default::default()
            };
        }
    };
    let mut config = CustomKeybindingsConfig {
        migrated_shape,
        ..Default::default()
    };
    for (index, original_entry) in entries.iter().enumerate() {
        if command_of(original_entry).is_some_and(retired_legacy_command) {
            config.migrated_legacy_count += 1;
            continue;
        }
        let (entry, migrated_command) = normalize_legacy_command(original_entry);
        if migrated_command {
            config.migrated_legacy_count += 1;
        }
        if check_rule(&entry).is_err() {
            config.invalid_entries.push((index, original_entry.clone()));
        } else {
            config.rules.push(entry);
        }
    }
    let (rules, migrated_default_count) = migrate_outdated_default_rules(&config.rules);
    config.rules = rules;
    config.migrated_default_count = migrated_default_count;
    config
}

fn load_writable_custom_config() -> Result<CustomKeybindingsConfig, WsErr> {
    let config = load_custom_config();
    if let Some(detail) = config.malformed.as_deref() {
        Err(err(detail))
    } else {
        Ok(config)
    }
}

fn persisted_rules_with_invalid(config: &CustomKeybindingsConfig, rules: &[Value]) -> Vec<Value> {
    let mut persisted = rules.to_vec();
    persisted.extend(
        config
            .invalid_entries
            .iter()
            .map(|(_, entry)| entry.clone()),
    );
    persisted
}

fn save_rules(rules: &[Value]) -> Result<(), WsErr> {
    let text = serde_json::to_string_pretty(rules).map_err(|e| err(format!("encode: {e}")))?;
    let path = rules_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(format!("cannot create keybindings directory: {e}")))?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, format!("{text}\n"))
        .map_err(|e| err(format!("cannot write keybindings.json: {e}")))?;
    let result = std::fs::rename(&temporary, &path).map_err(|e| {
        let _ = std::fs::remove_file(&temporary);
        err(format!("cannot replace keybindings.json: {e}"))
    });
    if result.is_ok() {
        notify_changed();
    }
    result
}

fn valid_command(command: &str) -> bool {
    if STATIC_COMMANDS.contains(&command) {
        return true;
    }
    if let Some(mid) = command
        .strip_prefix("script.")
        .and_then(|s| s.strip_suffix(".run"))
    {
        return !mid.is_empty()
            && mid.len() <= 24
            && mid
                .chars()
                .enumerate()
                .all(|(i, c)| c.is_ascii_lowercase() || c.is_ascii_digit() || (i > 0 && c == '-'));
    }
    false
}

fn rule_identity(rule: &Value) -> Result<Option<String>, WsErr> {
    kb::keybinding_rule_identity(rule.clone()).map_err(|e| err(e))
}

fn check_rule(rule: &Value) -> Result<(), WsErr> {
    let key = rule.get("key").and_then(Value::as_str).unwrap_or_default();
    let command = rule
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if key.trim().is_empty() || key.len() > 64 {
        return Err(err("rule.key must be 1-64 characters"));
    }
    if !valid_command(command) {
        return Err(err(format!("unknown command: {command}")));
    }
    if let Some(when) = rule.get("when").and_then(Value::as_str) {
        if when.trim().is_empty() {
            return Err(err("rule.when must be non-empty"));
        }
    }
    if rule_identity(rule)?.is_none() {
        return Err(err("rule does not compile"));
    }
    Ok(())
}

fn resolved(rules: &[Value]) -> Vec<Value> {
    rules
        .iter()
        .filter_map(|r| kb::compile_keybinding_rule(r.clone()).ok())
        .filter(|v| !v.is_null())
        .collect()
}

fn shipped_rule_index(rule: &Value) -> Option<usize> {
    let identity = rule_identity(rule).ok().flatten()?;
    default_rules().iter().position(|default| {
        rule_identity(default).ok().flatten().as_deref() == Some(identity.as_str())
    })
}

/// Later rules win, and shipped pairs that intentionally share a key keep their
/// relative order. Restoring a shipped rule inserts it before the shipped rules
/// that follow it; custom rules append and therefore win.
fn insert_keybinding_rule(rules: &mut Vec<Value>, rule: Value) {
    let Some(shipped_index) = shipped_rule_index(&rule) else {
        rules.push(rule);
        return;
    };
    let insert_at = rules.iter().position(|existing| {
        shipped_rule_index(existing).is_some_and(|index| index > shipped_index)
    });
    match insert_at {
        Some(index) => rules.insert(index, rule),
        None => rules.push(rule),
    }
}

fn insert_shipped_rules(rules: &mut Vec<Value>, command: &str) {
    for default in default_rules() {
        if default.get("command").and_then(Value::as_str) == Some(command) {
            insert_keybinding_rule(rules, default);
        }
    }
}

fn materialize_shipped_rules(rules: &mut Vec<Value>, command: &str) {
    if rules.iter().any(|rule| rule.get("command").and_then(Value::as_str) == Some(command)) {
        return;
    }
    insert_shipped_rules(rules, command);
}

fn apply_set(rules: &mut Vec<Value>, rule: &Value, replacing: Option<&Value>) -> Result<(), WsErr> {
    check_rule(rule)?;
    let command = rule.get("command").and_then(Value::as_str).unwrap_or_default();
    let identity = rule_identity(rule)?.unwrap();
    materialize_shipped_rules(rules, command);
    if let Some(rep) = replacing {
        check_rule(rep)?;
        if rep.get("command").and_then(Value::as_str) != Some(command) {
            return Err(err("a shortcut can only replace one of its own command"));
        }
        let rep_id = rule_identity(rep)?.unwrap();
        if !rules.iter().any(|existing| rule_identity(existing).ok().flatten().as_deref() == Some(rep_id.as_str())) {
            return Err(err("keybindings changed on disk; reload and retry"));
        }
        rules.retain(|r| {
            rule_identity(r)
                .ok()
                .flatten()
                .map(|id| id != rep_id)
                .unwrap_or(true)
        });
    }
    rules.retain(|r| {
        !(r.get("command").and_then(Value::as_str) == Some(command)
            && r.get("key").and_then(Value::as_str) == Some("unassigned"))
    });
    rules.retain(|r| {
        rule_identity(r)
            .ok()
            .flatten()
            .map(|id| id != identity)
            .unwrap_or(true)
    });
    insert_keybinding_rule(rules, rule.clone());
    Ok(())
}

fn apply_remove(rules: &mut Vec<Value>, rule: &Value) -> Result<(), WsErr> {
    let identity = rule_identity(rule)?.ok_or_else(|| err("rule does not compile"))?;
    let command = rule.get("command").and_then(Value::as_str).unwrap_or_default();
    materialize_shipped_rules(rules, command);
    if !rules.iter().any(|existing| rule_identity(existing).ok().flatten().as_deref() == Some(identity.as_str())) {
        return Err(err("keybindings changed on disk; reload and retry"));
    }
    rules.retain(|r| {
        rule_identity(r)
            .ok()
            .flatten()
            .map(|id| id != identity)
            .unwrap_or(true)
    });
    if !rules.iter().any(|existing| existing.get("command").and_then(Value::as_str) == Some(command))
        && default_rules().iter().any(|default| default.get("command").and_then(Value::as_str) == Some(command))
    {
        rules.push(json!({ "key": "unassigned", "command": command }));
    }
    Ok(())
}

fn apply_reset(rules: &mut Vec<Value>, command: Option<&str>) -> Result<(), WsErr> {
    let defaults = default_rules();
    match command {
        Some(cmd) => {
            if !valid_command(cmd) {
                return Err(err(format!("unknown command: {cmd}")));
            }
            rules.retain(|r| r.get("command").and_then(Value::as_str) != Some(cmd));
            for d in defaults {
                if d.get("command").and_then(Value::as_str) == Some(cmd) {
                    insert_keybinding_rule(rules, d);
                }
            }
        }
        None => {
            // Project script shortcuts are owned by their project, not by the
            // built-in reset, matching upstream applyKeybindingEdits.
            let script_rules: Vec<Value> = rules
                .iter()
                .filter(|rule| {
                    rule.get("command")
                        .and_then(Value::as_str)
                        .map(|command| command.starts_with("script.") && command.ends_with(".run"))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            *rules = defaults;
            rules.extend(script_rules);
        }
    }
    Ok(())
}

/// Compiled default rules — the `DEFAULT_RESOLVED_KEYBINDINGS` equivalent.
pub fn default_resolved() -> Vec<Value> {
    resolved(&default_rules())
}

fn shortcut_context(rule: &Value) -> Option<String> {
    let key = rule.get("key").and_then(Value::as_str)?;
    let parsed = kb::parse_keybinding_shortcut(json!(key)).ok()?;
    let encoded = kb::encode_keybinding_shortcut(parsed).ok().flatten()?;
    Some(format!(
        "{encoded}\u{0}{}",
        rule.get("when").and_then(Value::as_str).unwrap_or("")
    ))
}

/// Upstream startup synchronization: a fresh install materializes the shipped
/// rules; existing valid configs gain missing shipped commands unless one of
/// their shortcuts is already owned by a user rule or the write cap would be
/// exceeded. Malformed/invalid files are left untouched and surface as issues.
pub fn sync_defaults_on_startup() -> Result<(), WsErr> {
    let path = rules_path();
    if !path.exists() {
        return save_rules(&default_rules());
    }
    let custom = load_custom_config();
    if custom.malformed.is_some() || !custom.invalid_entries.is_empty() {
        return Ok(());
    }
    let mut rules = custom.rules.clone();
    let existing_commands: std::collections::HashSet<&str> = rules
        .iter()
        .filter_map(|rule| rule.get("command").and_then(Value::as_str))
        .collect();
    let mut missing = Vec::new();
    for default in default_rules() {
        let command = default
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if existing_commands.contains(command) {
            continue;
        }
        let default_context = shortcut_context(&default);
        if default_context.as_ref().is_some_and(|context| {
            rules
                .iter()
                .any(|rule| shortcut_context(rule).as_ref() == Some(context))
        }) {
            continue;
        }
        missing.push(default);
    }
    let backfill_exceeds_limit =
        !missing.is_empty() && exceeds_keybinding_limit(rules.len(), rules.len() + missing.len());
    if missing.is_empty() || backfill_exceeds_limit {
        if custom.migrated_legacy_count > 0
            || custom.migrated_default_count > 0
            || custom.migrated_shape
        {
            save_rules(&rules)?;
        }
        return Ok(());
    }
    rules.extend(missing);
    save_rules(&rules)
}

/// Match upstream `mergeWithDefaultKeybindings`: any valid custom entry for a
/// command replaces every shipped binding for that command, while commands the
/// user never touched keep their defaults.
fn merge_with_default_keybindings(custom: &[Value]) -> Vec<Value> {
    if custom.is_empty() {
        return default_rules();
    }
    let active_start = custom.len().saturating_sub(MAX_KEYBINDINGS_COUNT);
    let active_custom = &custom[active_start..];
    let overridden: std::collections::HashSet<String> = active_custom
        .iter()
        .filter_map(|rule| {
            rule.get("command")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let mut merged: Vec<Value> = default_rules()
        .into_iter()
        .filter(|rule| {
            rule.get("command")
                .and_then(Value::as_str)
                .map(|command| !overridden.contains(command))
                .unwrap_or(true)
        })
        .collect();
    merged.extend(active_custom.iter().cloned());
    merged
}

/// `keybindings.loadConfigState` equivalent: merged resolved rules plus
/// non-fatal issues (malformed file, or entries that fail to compile).
pub fn config_state() -> Value {
    let custom = load_custom_config();
    if let Some(detail) = custom.malformed.as_deref() {
        let message = if detail.trim().is_empty() {
            "Invalid keybindings configuration.".to_string()
        } else {
            detail.trim().to_string()
        };
        return json!({
            "keybindings": resolved(&default_rules()),
            "issues": [{
                "kind": "keybindings.malformed-config",
                "message": message
            }]
        });
    }
    let issues: Vec<Value> = custom
        .invalid_entries
        .iter()
        .map(|(index, _)| {
            json!({
                "kind": "keybindings.invalid-entry",
                "index": index,
                "message": "Invalid keybindings configuration."
            })
        })
        .collect();
    let merged = merge_with_default_keybindings(&custom.rules);
    json!({ "keybindings": resolved(&merged), "issues": issues })
}

fn exceeds_keybinding_limit(previous_count: usize, next_count: usize) -> bool {
    next_count > MAX_KEYBINDINGS_COUNT && next_count > previous_count
}

fn validate_write_limit(previous_count: usize, next_count: usize) -> Result<(), WsErr> {
    if exceeds_keybinding_limit(previous_count, next_count) {
        Err(err(format!(
            "You have reached the limit of {MAX_KEYBINDINGS_COUNT} shortcuts. Remove some before adding more."
        )))
    } else {
        Ok(())
    }
}

pub fn upsert_keybinding(payload: &Value) -> Result<Value, WsErr> {
    let rule = payload
        .get("rule")
        .cloned()
        .ok_or_else(|| err("rule is required"))?;
    let custom = load_writable_custom_config()?;
    let mut rules = custom.rules.clone();
    let previous_count = rules.len();
    apply_set(&mut rules, &rule, payload.get("replacing"))?;
    let (rules, _) = migrate_outdated_default_rules(&rules);
    validate_write_limit(previous_count, rules.len())?;
    let persisted = persisted_rules_with_invalid(&custom, &rules);
    save_rules(&persisted)?;
    Ok(json!({ "keybindings": resolved(&merge_with_default_keybindings(&rules)) }))
}

pub fn edit_keybindings(payload: &Value) -> Result<Value, WsErr> {
    let edits = payload
        .get("edits")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty() && a.len() <= MAX_EDITS)
        .ok_or_else(|| err("edits is required"))?;
    let custom = load_writable_custom_config()?;
    let mut rules = custom.rules.clone();
    let previous_count = rules.len();
    for edit in edits {
        match edit.get("type").and_then(Value::as_str) {
            Some("set") => {
                let rule = edit
                    .get("rule")
                    .cloned()
                    .ok_or_else(|| err("edit.rule is required"))?;
                apply_set(&mut rules, &rule, edit.get("replacing"))?;
            }
            Some("remove") => {
                let rule = edit
                    .get("rule")
                    .cloned()
                    .ok_or_else(|| err("edit.rule is required"))?;
                apply_remove(&mut rules, &rule)?;
            }
            Some("reset") => {
                let cmd = edit.get("command").and_then(Value::as_str);
                apply_reset(&mut rules, cmd)?;
            }
            _ => return Err(err("unknown edit type")),
        }
    }
    let (rules, _) = migrate_outdated_default_rules(&rules);
    validate_write_limit(previous_count, rules.len())?;
    let persisted = persisted_rules_with_invalid(&custom, &rules);
    save_rules(&persisted)?;
    Ok(json!({ "keybindings": resolved(&merge_with_default_keybindings(&rules)) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_command_replaces_all_default_rules_for_that_command() {
        let custom = vec![json!({
            "key": "ctrl+alt+y",
            "command": "sidebar.toggle",
            "when": "!terminalFocus"
        })];
        let merged = merge_with_default_keybindings(&custom);
        let sidebar: Vec<&Value> = merged
            .iter()
            .filter(|rule| rule.get("command").and_then(Value::as_str) == Some("sidebar.toggle"))
            .collect();
        assert_eq!(sidebar.len(), 1);
        assert_eq!(sidebar[0].get("key").and_then(Value::as_str), Some("ctrl+alt+y"));
        assert!(merged.iter().any(|rule| rule.get("command").and_then(Value::as_str) == Some("terminal.toggle")));
    }


    #[test]
    fn removing_last_shipped_binding_writes_unassigned_marker() {
        let mut rules = Vec::new();
        let rule = json!({
            "key": "mod+b",
            "command": "sidebar.toggle",
            "when": "!terminalFocus"
        });
        apply_remove(&mut rules, &rule).expect("remove shipped rule");
        assert!(!rules.iter().any(|r| r.get("key").and_then(Value::as_str) == Some("mod+b")));
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["key"], "mod+s");
        let remaining = rules[0].clone();
        apply_remove(&mut rules, &remaining).expect("remove second shipped rule");
        assert!(rules.iter().any(|r| {
            r.get("command").and_then(Value::as_str) == Some("sidebar.toggle")
                && r.get("key").and_then(Value::as_str) == Some("unassigned")
        }));
    }

    #[test]
    fn set_materializes_shipped_rules_before_replacing() {
        let mut rules = Vec::new();
        let replacing = json!({
            "key": "mod+b",
            "command": "sidebar.toggle",
            "when": "!terminalFocus"
        });
        let rule = json!({
            "key": "ctrl+alt+y",
            "command": "sidebar.toggle",
            "when": "!terminalFocus"
        });
        apply_set(&mut rules, &rule, Some(&replacing)).expect("replace shipped rule");
        assert!(!rules.iter().any(|r| r.get("key").and_then(Value::as_str) == Some("mod+b")));
        assert!(rules.iter().any(|r| r.get("key").and_then(Value::as_str) == Some("ctrl+alt+y")));
    }

    #[test]
    fn stale_replacement_is_rejected() {
        let mut rules = vec![json!({"key":"ctrl+alt+z","command":"sidebar.toggle"})];
        let replacing = json!({
            "key": "mod+b",
            "command": "sidebar.toggle",
            "when": "!terminalFocus"
        });
        let rule = json!({"key":"ctrl+alt+y","command":"sidebar.toggle"});
        assert!(apply_set(&mut rules, &rule, Some(&replacing)).is_err());
    }


    #[test]
    fn reset_all_preserves_project_script_rules() {
        let mut rules = vec![
            json!({"key":"ctrl+alt+1","command":"sidebar.toggle"}),
            json!({"key":"ctrl+alt+2","command":"script.build.run"}),
        ];
        apply_reset(&mut rules, None).expect("reset all");
        assert!(rules.iter().any(|r| r.get("command").and_then(Value::as_str) == Some("script.build.run")));
        assert!(!rules.iter().any(|r| r.get("key").and_then(Value::as_str) == Some("ctrl+alt+1")));
    }


    #[test]
    fn shipped_rule_insert_preserves_intentional_order_pairs() {
        let close_active = default_rules()
            .into_iter()
            .find(|rule| rule.get("command").and_then(Value::as_str) == Some("terminal.workspace.closeActive"))
            .expect("workspace close default");
        let close_terminal = default_rules()
            .into_iter()
            .find(|rule| rule.get("command").and_then(Value::as_str) == Some("terminal.close"))
            .expect("terminal close default");
        let mut rules = vec![close_active];
        insert_keybinding_rule(&mut rules, close_terminal);
        assert_eq!(rules[0].get("command").and_then(Value::as_str), Some("terminal.close"));
        assert_eq!(rules[1].get("command").and_then(Value::as_str), Some("terminal.workspace.closeActive"));
    }

    #[test]
    fn write_limit_allows_shrinking_an_over_cap_config() {
        assert!(exceeds_keybinding_limit(256, 257));
        assert!(!exceeds_keybinding_limit(260, 257));
        assert!(!exceeds_keybinding_limit(255, 256));
    }

    #[test]
    fn legacy_save_migration_preserves_custom_chords_and_runs_once() {
        let original = vec![
            json!({"key":"mod+b","command":"sidebar.toggle","when":"!terminalFocus"}),
            json!({"key":"mod+s","command":"editor.file.save","when":"!terminalFocus"}),
        ];
        let (upgraded, count) = migrate_outdated_default_rules(&original);
        assert_eq!(count, 2);
        assert_eq!(upgraded[1]["command"], "sidebar.toggle");
        assert_eq!(upgraded[2]["when"], "editorFocus");
        assert_eq!(migrate_outdated_default_rules(&upgraded).1, 0);
        let mut custom = original;
        custom.push(json!({"key":"ctrl+s","command":"search.files"}));
        assert_eq!(migrate_outdated_default_rules(&custom).1, 1);
    }

    #[test]
    fn empty_custom_config_uses_defaults() {
        let merged = merge_with_default_keybindings(&[]);
        assert_eq!(merged.len(), default_rules().len());
    }

    #[test]
    fn historical_top_level_shapes_decode_to_canonical_entries() {
        assert_eq!(decode_raw_entries("  \n").expect("blank").1, true);
        assert_eq!(decode_raw_entries("null").expect("null").1, true);
        assert_eq!(decode_raw_entries("{}").expect("empty object").1, true);

        let wrapped =
            decode_raw_entries(r#"{"keybindings":[{"key":"mod+k","command":"sidebar.search"}]}"#)
                .expect("wrapped entries");
        assert!(wrapped.1);
        assert_eq!(wrapped.0.len(), 1);

        let single = decode_raw_entries(r#"{"key":"mod+j","command":"terminal.toggle"}"#)
            .expect("single rule object");
        assert!(single.1);
        assert_eq!(single.0.len(), 1);

        let array = decode_raw_entries(r#"[{"key":"mod+j","command":"terminal.toggle"}]"#)
            .expect("canonical array");
        assert!(!array.1);
        assert!(decode_raw_entries(r#"{"keybindings":{"key":"mod+j"}}"#).is_err());
    }

    #[test]
    fn legacy_commands_are_aliased_or_retired() {
        let alias = json!({"key":"mod+shift+p","command":"commandPalette.toggle"});
        let (normalized, migrated) = normalize_legacy_command(&alias);
        assert!(migrated);
        assert_eq!(command_of(&normalized), Some("sidebar.search"));
        assert!(retired_legacy_command("chat.newGemini"));
        assert!(retired_legacy_command("modelPicker.jump.1"));
        assert!(retired_legacy_command("composer.modelPicker.jump.9"));
        assert!(!retired_legacy_command("thread.jump.1"));
        assert!(!retired_legacy_command("modelPicker.jump.0"));
    }

    #[test]
    fn outdated_shipped_defaults_migrate_without_touching_custom_rules() {
        let rules = vec![
            json!({"key":"mod+alt+arrowleft","command":"threadTab.previous","when":"isMac"}),
            json!({"key":"mod+alt+arrowright","command":"threadTab.next","when":"isMac"}),
            json!({"key":"mod+alt+arrowleft","command":"space.previous","when":"!terminalFocus"}),
            json!({"key":"ctrl+tab","command":"view.recent.next","when":"!terminalFocus"}),
            json!({"key":"mod+k","command":"sidebar.search"}),
            json!({"key":"ctrl+alt+n","command":"chat.new","when":"!terminalFocus"}),
            json!({"key":"mod+1","command":"terminal.workspace.terminal","when":"terminalWorkspaceOpen"}),
            json!({"key":"mod+2","command":"terminal.workspace.chat","when":"terminalWorkspaceOpen"}),
            json!({"key":"mod+1","command":"thread.jump.1","when":"!terminalFocus && !terminalWorkspaceOpen"}),
            json!({"key":"mod+shift+3","command":"thread.jump.3","when":"!terminalFocus && !terminalWorkspaceOpen"}),
        ];
        let (migrated, count) = migrate_outdated_default_rules(&rules);
        assert_eq!(count, 8);
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("threadTab.previous")
                && rule.get("key").and_then(Value::as_str) == Some("mod+ctrl+arrowleft")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("space.previous")
                && rule.get("key").and_then(Value::as_str) == Some("mod+alt+arrowleft")
                && rule.get("when").and_then(Value::as_str) == Some("!terminalFocus")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("view.recent.next")
                && rule.get("key").and_then(Value::as_str) == Some("ctrl+tab")
                && rule.get("when").is_none()
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("sidebar.search")
                && rule.get("key").and_then(Value::as_str) == Some("cmd+k")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("sidebar.search")
                && rule.get("key").and_then(Value::as_str) == Some("ctrl+k")
                && rule.get("when").and_then(Value::as_str) == Some("!isMac")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("chat.new")
                && rule.get("when").and_then(Value::as_str) == Some("!terminalFocus || isMac")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("terminal.workspace.terminal")
                && rule.get("key").and_then(Value::as_str) == Some("ctrl+1")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("terminal.workspace.chat")
                && rule.get("key").and_then(Value::as_str) == Some("ctrl+2")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("thread.jump.1")
                && rule.get("when").and_then(Value::as_str)
                    == Some("(!terminalFocus && !terminalWorkspaceOpen) || isMac")
        }));
        assert!(migrated.iter().any(|rule| {
            command_of(rule) == Some("thread.jump.3")
                && rule.get("when").and_then(Value::as_str)
                    == Some("!terminalFocus && !terminalWorkspaceOpen")
        }));
    }

    #[test]
    fn runtime_merge_keeps_only_the_newest_custom_rules_at_the_cap() {
        let custom: Vec<Value> = (0..(MAX_KEYBINDINGS_COUNT + 4))
            .map(|index| {
                json!({
                    "key": format!("ctrl+alt+{index}"),
                    "command": format!("script.rule-{index}.run")
                })
            })
            .collect();
        let merged = merge_with_default_keybindings(&custom);
        let custom_commands: Vec<&str> = merged
            .iter()
            .filter_map(|rule| command_of(rule))
            .filter(|command| command.starts_with("script."))
            .collect();
        assert_eq!(custom_commands.len(), MAX_KEYBINDINGS_COUNT);
        assert!(!custom_commands.contains(&"script.rule-0.run"));
        let last_command = format!("script.rule-{}.run", MAX_KEYBINDINGS_COUNT + 3);
        assert!(custom_commands.contains(&last_command.as_str()));
    }
}
