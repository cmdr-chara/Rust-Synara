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

fn load_rules() -> Vec<Value> {
    std::fs::read_to_string(rules_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default()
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
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let Ok(mut rules) = serde_json::from_str::<Vec<Value>>(&text) else {
        return Ok(());
    };
    if rules.iter().any(|rule| check_rule(rule).is_err()) {
        return Ok(());
    }
    let existing_commands: std::collections::HashSet<&str> = rules
        .iter()
        .filter_map(|rule| rule.get("command").and_then(Value::as_str))
        .collect();
    let mut missing = Vec::new();
    for default in default_rules() {
        let command = default.get("command").and_then(Value::as_str).unwrap_or_default();
        if existing_commands.contains(command) {
            continue;
        }
        let default_context = shortcut_context(&default);
        if default_context.as_ref().is_some_and(|context| {
            rules.iter().any(|rule| shortcut_context(rule).as_ref() == Some(context))
        }) {
            continue;
        }
        missing.push(default);
    }
    if missing.is_empty() || exceeds_keybinding_limit(rules.len(), rules.len() + missing.len()) {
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
    let overridden: std::collections::HashSet<&str> = custom
        .iter()
        .filter_map(|rule| rule.get("command").and_then(Value::as_str))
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
    merged.extend(custom.iter().cloned());
    merged
}

/// `keybindings.loadConfigState` equivalent: merged resolved rules plus
/// non-fatal issues (malformed file, or entries that fail to compile).
pub fn config_state() -> Value {
    let raw = std::fs::read_to_string(rules_path());
    match raw {
        Ok(text) => match serde_json::from_str::<Vec<Value>>(&text) {
            Ok(rules) => {
                let mut valid_rules = Vec::new();
                let mut issues = Vec::new();
                for (i, rule) in rules.iter().enumerate() {
                    let id = rule_identity(rule).ok().flatten();
                    if check_rule(rule).is_err() || id.is_none() {
                        issues.push(json!({
                            "kind": "keybindings.invalid-entry",
                            "index": i,
                            "message": "Invalid keybindings configuration."
                        }));
                    } else {
                        valid_rules.push(rule.clone());
                    }
                }
                let merged = merge_with_default_keybindings(&valid_rules);
                json!({ "keybindings": resolved(&merged), "issues": issues })
            }
            Err(_) => json!({
                "keybindings": resolved(&default_rules()),
                "issues": [{
                    "kind": "keybindings.malformed-config",
                    "message": "Invalid keybindings configuration."
                }]
            }),
        },
        Err(_) => json!({ "keybindings": resolved(&default_rules()), "issues": [] }),
    }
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
    let mut rules = load_rules();
    let previous_count = rules.len();
    apply_set(&mut rules, &rule, payload.get("replacing"))?;
    validate_write_limit(previous_count, rules.len())?;
    save_rules(&rules)?;
    Ok(json!({ "keybindings": resolved(&merge_with_default_keybindings(&rules)) }))
}

pub fn edit_keybindings(payload: &Value) -> Result<Value, WsErr> {
    let edits = payload
        .get("edits")
        .and_then(|v| v.as_array())
        .filter(|a| !a.is_empty() && a.len() <= MAX_EDITS)
        .ok_or_else(|| err("edits is required"))?;
    let mut rules = load_rules();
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
    validate_write_limit(previous_count, rules.len())?;
    save_rules(&rules)?;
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
    fn empty_custom_config_uses_defaults() {
        let merged = merge_with_default_keybindings(&[]);
        assert_eq!(merged.len(), default_rules().len());
    }
}
