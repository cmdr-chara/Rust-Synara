//! Server-provided keybinding resolution, mirroring apps/web/src/keybindings.ts.

use rune::{Key, KeyEvent};
use serde_json::Value;

fn bool_field(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool).unwrap_or(false)
}

pub fn is_unassigned(rule: &Value) -> bool {
    rule.pointer("/shortcut/key").and_then(Value::as_str) == Some("unassigned")
}

pub fn evaluate_when_node(node: &Value, context: &dyn Fn(&str) -> bool) -> bool {
    match node.get("type").and_then(Value::as_str) {
        Some("identifier") => match node.get("name").and_then(Value::as_str) {
            Some("true") => true,
            Some("false") => false,
            Some(name) => context(name),
            None => false,
        },
        Some("not") => !evaluate_when_node(node.get("node").unwrap_or(&Value::Null), context),
        Some("and") => {
            evaluate_when_node(node.get("left").unwrap_or(&Value::Null), context)
                && evaluate_when_node(node.get("right").unwrap_or(&Value::Null), context)
        }
        Some("or") => {
            evaluate_when_node(node.get("left").unwrap_or(&Value::Null), context)
                || evaluate_when_node(node.get("right").unwrap_or(&Value::Null), context)
        }
        _ => false,
    }
}

pub fn matches_when(rule: &Value, context: &dyn Fn(&str) -> bool) -> bool {
    match rule.get("whenAst") {
        None | Some(Value::Null) => true,
        Some(node) => evaluate_when_node(node, context),
    }
}

fn normalized_event_key(ev: &KeyEvent) -> Option<String> {
    let command_key;
    let raw = match &ev.key {
        Key::Text(text) => text.as_str(),
        Key::Command(key) => {
            command_key = key.to_ascii_lowercase().to_string();
            command_key.as_str()
        }
        Key::Enter => "enter",
        Key::Escape => "escape",
        Key::Tab => "tab",
        Key::Left => "arrowleft",
        Key::Right => "arrowright",
        Key::Up => "arrowup",
        Key::Down => "arrowdown",
        Key::Home => "home",
        Key::End => "end",
        Key::PageUp => "pageup",
        Key::PageDown => "pagedown",
        Key::Backspace => "backspace",
        Key::Delete => "delete",
        Key::Insert => "insert",
        Key::Function(number) => return Some(format!("f{number}")),
        _ => return None,
    };
    let normalized = raw.to_lowercase();
    let normalized = match normalized.as_str() {
        "esc" => "escape",
        "{" => "[",
        "}" => "]",
        other => other,
    };
    Some(normalized.to_string())
}

fn shortcut_value<'a>(rule: &'a Value) -> Option<&'a Value> {
    rule.get("shortcut").filter(|shortcut| shortcut.is_object())
}

pub fn matches_shortcut(rule: &Value, ev: &KeyEvent) -> bool {
    let Some(shortcut) = shortcut_value(rule) else {
        return false;
    };
    let Some(key) = shortcut.get("key").and_then(Value::as_str) else {
        return false;
    };
    if key == "unassigned" || normalized_event_key(ev).as_deref() != Some(key) {
        return false;
    }
    let is_mac = cfg!(target_os = "macos");
    let expected_meta = bool_field(shortcut, "metaKey") || (bool_field(shortcut, "modKey") && is_mac);
    let expected_ctrl = bool_field(shortcut, "ctrlKey") || (bool_field(shortcut, "modKey") && !is_mac);
    let event_meta = ev.mods.logo;
    let event_ctrl = ev.mods.ctrl;
    event_meta == expected_meta
        && event_ctrl == expected_ctrl
        && ev.mods.shift == bool_field(shortcut, "shiftKey")
        && ev.mods.alt == bool_field(shortcut, "altKey")
}

/// Resolves the last matching binding, exactly like the web resolver. Rules
/// later in the server config win; unassigned and retired split rules only
/// shadow older defaults and never dispatch themselves.
pub fn resolve_command(
    bindings: &[Value],
    ev: &KeyEvent,
    context: &dyn Fn(&str) -> bool,
) -> Option<String> {
    for rule in bindings.iter().rev() {
        let command = rule.get("command").and_then(Value::as_str).unwrap_or("");
        if command.is_empty() || command.starts_with("terminal.split") || is_unassigned(rule) {
            continue;
        }
        if matches_when(rule, context) && matches_shortcut(rule, ev) {
            return Some(command.to_string());
        }
    }
    None
}

fn collect_when_identifiers(node: &Value, names: &mut Vec<String>) {
    match node.get("type").and_then(Value::as_str) {
        Some("identifier") => {
            if let Some(name) = node.get("name").and_then(Value::as_str) {
                if name != "true" && name != "false" && name != "isMac" && !names.iter().any(|n| n == name) {
                    names.push(name.to_string());
                }
            }
        }
        Some("not") => collect_when_identifiers(node.get("node").unwrap_or(&Value::Null), names),
        Some("and") | Some("or") => {
            collect_when_identifiers(node.get("left").unwrap_or(&Value::Null), names);
            collect_when_identifiers(node.get("right").unwrap_or(&Value::Null), names);
        }
        _ => {}
    }
}

/// Upstream editor visibility is existential: focus-dependent conditions only
/// need one possible application state, while platform facts stay fixed.
fn when_can_hold_on_platform(rule: &Value) -> bool {
    let Some(node) = rule.get("whenAst") else {
        return true;
    };
    let mut names = Vec::new();
    collect_when_identifiers(node, &mut names);
    if names.len() > 12 {
        return true;
    }
    for mask in 0..(1usize << names.len()) {
        let possible = evaluate_when_node(node, &|name| {
            if name == "isMac" {
                cfg!(target_os = "macos")
            } else {
                names
                    .iter()
                    .position(|candidate| candidate == name)
                    .map(|index| (mask & (1usize << index)) != 0)
                    .unwrap_or(false)
            }
        });
        if possible {
            return true;
        }
    }
    false
}

fn format_key_label(key: &str) -> String {
    match key {
        " " => "Space".into(),
        "escape" => "Esc".into(),
        "arrowup" => "Up".into(),
        "arrowdown" => "Down".into(),
        "arrowleft" => "Left".into(),
        "arrowright" => "Right".into(),
        "pageup" => "PgUp".into(),
        "pagedown" => "PgDn".into(),
        key if key.chars().count() == 1 => key.to_uppercase(),
        key => {
            let mut chars = key.chars();
            chars.next().map(|first| first.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        }
    }
}

pub fn format_shortcut_label(shortcut: &Value) -> String {
    let key = shortcut.get("key").and_then(Value::as_str).unwrap_or("");
    if key == "unassigned" {
        return "Unassigned".into();
    }
    let key_label = format_key_label(key);
    let is_mac = cfg!(target_os = "macos");
    let show_meta = bool_field(shortcut, "metaKey") || (bool_field(shortcut, "modKey") && is_mac);
    let show_ctrl = bool_field(shortcut, "ctrlKey") || (bool_field(shortcut, "modKey") && !is_mac);
    let show_alt = bool_field(shortcut, "altKey");
    let show_shift = bool_field(shortcut, "shiftKey");
    if is_mac {
        return format!(
            "{}{}{}{}{}",
            if show_ctrl { "\u{2303}" } else { "" },
            if show_alt { "\u{2325}" } else { "" },
            if show_shift { "\u{21e7}" } else { "" },
            if show_meta { "\u{2318}" } else { "" },
            key_label,
        );
    }
    let mut parts = Vec::new();
    if show_ctrl {
        parts.push("Ctrl".to_string());
    }
    if show_alt {
        parts.push("Alt".to_string());
    }
    if show_shift {
        parts.push("Shift".to_string());
    }
    if show_meta {
        parts.push("Meta".to_string());
    }
    parts.push(key_label);
    parts.join("+")
}

pub fn label_for_command(
    bindings: &[Value],
    command: &str,
    _context: &dyn Fn(&str) -> bool,
) -> Option<String> {
    // Settings shows bindings that can apply somewhere on this platform, not
    // only bindings that pass the current transient focus context.
    for rule in bindings.iter().rev() {
        if rule.get("command").and_then(Value::as_str) != Some(command) || is_unassigned(rule) {
            continue;
        }
        if !when_can_hold_on_platform(rule) {
            continue;
        }
        if let Some(shortcut) = rule.get("shortcut") {
            return Some(format_shortcut_label(shortcut));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key_event(key: char, ctrl: bool, shift: bool, alt: bool) -> KeyEvent {
        KeyEvent {
            key: Key::Command(key),
            mods: rune::Mods {
                cmd: ctrl,
                ctrl,
                shift,
                alt,
                logo: false,
            },
        }
    }

    #[test]
    fn resolves_last_matching_binding() {
        let bindings = vec![
            json!({"command":"one","shortcut":{"key":"k","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false}}),
            json!({"command":"two","shortcut":{"key":"k","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false}}),
        ];
        let ev = key_event('k', true, false, false);
        assert_eq!(resolve_command(&bindings, &ev, &|_| false).as_deref(), Some("two"));
    }

    #[test]
    fn evaluates_when_expressions() {
        let rule = json!({
            "command":"terminal.close",
            "shortcut":{"key":"w","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false},
            "whenAst":{"type":"not","node":{"type":"identifier","name":"terminalFocus"}}
        });
        let ev = key_event('w', true, false, false);
        assert_eq!(resolve_command(&[rule.clone()], &ev, &|name| name == "terminalFocus"), None);
        assert_eq!(resolve_command(&[rule], &ev, &|_| false).as_deref(), Some("terminal.close"));
    }

    #[test]
    fn unassigned_rules_never_dispatch() {
        let bindings = vec![json!({"command":"one","shortcut":{"key":"unassigned","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":false}})];
        let ev = key_event('u', false, false, false);
        assert_eq!(resolve_command(&bindings, &ev, &|_| false), None);
    }
    #[test]
    fn focus_dependent_rules_still_have_settings_labels() {
        let bindings = vec![json!({
            "command": "sidebar.toggle",
            "shortcut": {"key":"b","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true},
            "whenAst": {"type":"not","node":{"type":"identifier","name":"terminalFocus"}}
        })];
        let label = label_for_command(&bindings, "sidebar.toggle", &|_| false);
        assert!(label.is_some());
        assert_ne!(label.as_deref(), Some("Unassigned"));
    }

    #[test]
    fn impossible_focus_combination_has_no_settings_label() {
        let bindings = vec![json!({
            "command": "sidebar.toggle",
            "shortcut": {"key":"b","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true},
            "whenAst": {"type":"and","left":{"type":"identifier","name":"terminalFocus"},"right":{"type":"not","node":{"type":"identifier","name":"terminalFocus"}}}
        })];
        assert_eq!(label_for_command(&bindings, "sidebar.toggle", &|_| true), None);
    }

}
