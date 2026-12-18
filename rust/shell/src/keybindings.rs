//! Server-provided keybinding resolution, mirroring apps/web/src/keybindings.ts.

use rune::{Key, KeyEvent, PhysicalKeyCode};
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

pub fn shortcut_key_from_physical_key(key: PhysicalKeyCode) -> Option<&'static str> {
    use PhysicalKeyCode::*;
    match key {
        Space => Some(" "),
        BracketLeft => Some("["),
        BracketRight => Some("]"),
        Backslash => Some("\\"),
        Digit0 => Some("0"),
        Digit1 => Some("1"),
        Digit2 => Some("2"),
        Digit3 => Some("3"),
        Digit4 => Some("4"),
        Digit5 => Some("5"),
        Digit6 => Some("6"),
        Digit7 => Some("7"),
        Digit8 => Some("8"),
        Digit9 => Some("9"),
        KeyA => Some("a"),
        KeyB => Some("b"),
        KeyC => Some("c"),
        KeyD => Some("d"),
        KeyE => Some("e"),
        KeyF => Some("f"),
        KeyG => Some("g"),
        KeyH => Some("h"),
        KeyI => Some("i"),
        KeyJ => Some("j"),
        KeyK => Some("k"),
        KeyL => Some("l"),
        KeyM => Some("m"),
        KeyN => Some("n"),
        KeyO => Some("o"),
        KeyP => Some("p"),
        KeyQ => Some("q"),
        KeyR => Some("r"),
        KeyS => Some("s"),
        KeyT => Some("t"),
        KeyU => Some("u"),
        KeyV => Some("v"),
        KeyW => Some("w"),
        KeyX => Some("x"),
        KeyY => Some("y"),
        KeyZ => Some("z"),
        _ => None,
    }
}

fn plain_ascii_key(key: &str) -> bool {
    key.len() == 1 && key.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

/// Every key token a press can match as. Typed ASCII letters/digits stand
/// alone so layouts that move letters do not fire two bindings; punctuation
/// and modified characters also carry their physical-key alias.
fn resolved_event_keys(ev: &KeyEvent, physical: Option<PhysicalKeyCode>) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(typed) = normalized_event_key(ev) {
        let plain = plain_ascii_key(&typed);
        keys.push(typed);
        if plain {
            return keys;
        }
    }
    if let Some(alias) = physical.and_then(shortcut_key_from_physical_key) {
        if !keys.iter().any(|key| key == alias) {
            keys.push(alias.to_string());
        }
    }
    keys
}

pub fn matches_shortcut_with_physical(
    rule: &Value,
    ev: &KeyEvent,
    physical: Option<PhysicalKeyCode>,
) -> bool {
    let Some(shortcut) = shortcut_value(rule) else {
        return false;
    };
    let Some(key) = shortcut.get("key").and_then(Value::as_str) else {
        return false;
    };
    if key == "unassigned"
        || !resolved_event_keys(ev, physical)
            .iter()
            .any(|pressed| pressed == key)
    {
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
pub fn resolve_command_with_physical(
    bindings: &[Value],
    ev: &KeyEvent,
    physical: Option<PhysicalKeyCode>,
    context: &dyn Fn(&str) -> bool,
) -> Option<String> {
    for rule in bindings.iter().rev() {
        let command = rule.get("command").and_then(Value::as_str).unwrap_or("");
        if command.is_empty() || command.starts_with("terminal.split") || is_unassigned(rule) {
            continue;
        }
        if matches_when(rule, context) && matches_shortcut_with_physical(rule, ev, physical) {
            return Some(command.to_string());
        }
    }
    None
}

#[cfg(test)]
pub fn resolve_command(
    bindings: &[Value],
    ev: &KeyEvent,
    context: &dyn Fn(&str) -> bool,
) -> Option<String> {
    resolve_command_with_physical(bindings, ev, None, context)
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

pub fn shortcut_conflict_key(shortcut: &Value) -> String {
    let is_mac = cfg!(target_os = "macos");
    let meta = bool_field(shortcut, "metaKey") || (bool_field(shortcut, "modKey") && is_mac);
    let ctrl = bool_field(shortcut, "ctrlKey") || (bool_field(shortcut, "modKey") && !is_mac);
    format!(
        "{}|{}|{}|{}|{}",
        shortcut.get("key").and_then(Value::as_str).unwrap_or(""),
        if meta { "meta" } else { "" },
        if ctrl { "ctrl" } else { "" },
        if bool_field(shortcut, "shiftKey") { "shift" } else { "" },
        if bool_field(shortcut, "altKey") { "alt" } else { "" },
    )
}

pub fn shortcut_from_event_with_physical(
    ev: &KeyEvent,
    physical: Option<PhysicalKeyCode>,
) -> Option<Value> {
    if matches!(ev.key, Key::Modifier { .. } | Key::Media(_)) {
        return None;
    }
    let typed = normalized_event_key(ev)?;
    // Plain letters and digits are the characters the user's layout prints.
    // Shifted punctuation, dead-key output and non-ASCII text instead fall back
    // to the physical key when Rune reports one, matching browser `code`.
    let key = if plain_ascii_key(&typed) {
        typed
    } else {
        physical
            .and_then(shortcut_key_from_physical_key)
            .map(str::to_string)
            .unwrap_or(typed)
    };
    let is_mac = cfg!(target_os = "macos");
    Some(serde_json::json!({
        "key": key,
        "modKey": if is_mac { ev.mods.logo } else { ev.mods.ctrl },
        "metaKey": if is_mac { false } else { ev.mods.logo },
        "ctrlKey": if is_mac { ev.mods.ctrl } else { false },
        "altKey": ev.mods.alt,
        "shiftKey": ev.mods.shift,
    }))
}

#[cfg(test)]
pub fn shortcut_from_event(ev: &KeyEvent) -> Option<Value> {
    shortcut_from_event_with_physical(ev, None)
}

/// The printable character a Ctrl+Alt/Option chord types on layouts where
/// that combination is AltGr. When the recorded key is the physical position
/// rather than the typed character, saving the chord takes that character away
/// from text fields, so the recorder surfaces it as a caution.
pub fn typed_character_from_event(ev: &KeyEvent, shortcut: &Value) -> Option<String> {
    let is_mac = cfg!(target_os = "macos");
    let character_chord = if is_mac {
        ev.mods.alt && !ev.mods.logo && !ev.mods.ctrl && !ev.mods.shift
    } else {
        ev.mods.alt && ev.mods.ctrl && !ev.mods.logo && !ev.mods.shift
    };
    if !character_chord {
        return None;
    }
    let typed = match &ev.key {
        Key::Text(text) if text.chars().count() == 1 => text.chars().next(),
        Key::Command(key) => Some(*key),
        _ => None,
    }?;
    if !typed.is_ascii() || !typed.is_ascii_graphic() {
        return None;
    }
    let shortcut_key = shortcut.get("key").and_then(Value::as_str)?;
    if typed.to_ascii_lowercase().to_string() == shortcut_key {
        None
    } else {
        Some(typed.to_string())
    }
}

pub fn shortcut_has_command_modifier(shortcut: &Value) -> bool {
    bool_field(shortcut, "modKey") || bool_field(shortcut, "ctrlKey") || bool_field(shortcut, "metaKey") || bool_field(shortcut, "altKey")
}

pub fn shortcut_is_function_key(shortcut: &Value) -> bool {
    shortcut
        .get("key")
        .and_then(Value::as_str)
        .map(|key| {
            key.strip_prefix('f')
                .and_then(|number| number.parse::<u8>().ok())
                .map(|number| (1..=24).contains(&number))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

pub fn keybinding_value_from_shortcut(shortcut: &Value) -> Option<String> {
    keybindingrules_rs::port::encode_keybinding_shortcut(shortcut.clone()).ok().flatten()
}

pub fn encode_keybinding_rule(rule: &Value) -> Option<Value> {
    let encoded = keybindingrules_rs::port::encode_keybinding_rule(rule.clone()).ok()?;
    if encoded.get("key").and_then(Value::as_str).is_some() {
        Some(encoded)
    } else {
        None
    }
}

pub fn resolved_rule_identity(rule: &Value) -> Option<String> {
    keybindingrules_rs::port::resolved_keybinding_rule_identity(rule.clone()).ok()
}

/// All visible configured bindings for one command in config order, matching
/// the rows shown by the upstream shortcut editor.
pub fn visible_rules_for_command<'a>(bindings: &'a [Value], command: &str) -> Vec<&'a Value> {
    let mut rows = Vec::new();
    for rule in bindings.iter() {
        if rule.get("command").and_then(Value::as_str) == Some(command)
            && !is_unassigned(rule)
            && when_can_hold_on_platform(rule)
        {
            rows.push(rule);
        }
    }
    rows
}

fn when_nodes_can_hold_together(nodes: &[Option<&Value>]) -> bool {
    let mut names = Vec::new();
    for node in nodes.iter().flatten() {
        collect_when_identifiers(node, &mut names);
    }
    if names.len() > 12 {
        return true;
    }
    let mut focus_positions = Vec::new();
    for (index, name) in names.iter().enumerate() {
        if name.ends_with("Focus") {
            focus_positions.push(index);
        }
    }
    'masks: for mask in 0..(1usize << names.len()) {
        if focus_positions
            .iter()
            .filter(|index| (mask & (1usize << **index)) != 0)
            .count()
            > 1
        {
            continue;
        }
        let context = |name: &str| {
            if name == "isMac" {
                cfg!(target_os = "macos")
            } else {
                names
                    .iter()
                    .position(|candidate| candidate == name)
                    .map(|index| (mask & (1usize << index)) != 0)
                    .unwrap_or(false)
            }
        };
        for node in nodes.iter().flatten() {
            if !evaluate_when_node(node, &context) {
                continue 'masks;
            }
        }
        return true;
    }
    false
}

fn fixed_shortcut_entries() -> Vec<(Value, &'static str, Option<Value>)> {
    let chord = |key: &str, shift: bool, alt: bool| {
        serde_json::json!({
            "key": key,
            "modKey": true,
            "metaKey": false,
            "ctrlKey": false,
            "altKey": alt,
            "shiftKey": shift,
        })
    };
    let terminal_focus = serde_json::json!({"type":"identifier","name":"terminalFocus"});
    let mut entries = vec![
        (chord("c", false, false), "is reserved for Copy", None),
        (chord("v", false, false), "is reserved for Paste", None),
        (chord("x", false, false), "is reserved for Cut", None),
        (chord("a", false, false), "is reserved for Select All", None),
        (chord("z", false, false), "is reserved for Undo", None),
        (chord("z", true, false), "is reserved for Redo", None),
        (chord(",", false, false), "always opens Settings", None),
        (chord("/", false, false), "always opens the keybindings sheet", None),
        (chord("f", false, false), "searches the terminal while it has focus", Some(terminal_focus)),
    ];
    if cfg!(target_os = "macos") {
        entries.extend([
            (chord("q", false, false), "is reserved by macOS for Quit", None),
            (chord("h", false, false), "is reserved by macOS for Hide", None),
            (chord("m", false, false), "is reserved by macOS for Minimize", None),
            (chord("arrowleft", false, false), "moves to the start of a line", None),
            (chord("arrowright", false, false), "moves to the end of a line", None),
            (chord("arrowup", false, false), "moves to the start of a field", None),
            (chord("arrowdown", false, false), "moves to the end of a field", None),
            (chord("backspace", false, false), "deletes to the start of a line", None),
            (chord("arrowleft", false, true), "moves back one word", None),
            (chord("arrowright", false, true), "moves forward one word", None),
            (chord("backspace", false, true), "deletes the previous word", None),
            (chord("[", false, false), "always goes back in the desktop app", None),
            (chord("]", false, false), "always goes forward in the desktop app", None),
        ]);
    } else {
        entries.extend([
            (chord("y", false, false), "is reserved for Redo", None),
            (chord("arrowleft", false, false), "moves back one word", None),
            (chord("arrowright", false, false), "moves forward one word", None),
            (chord("backspace", false, false), "deletes the previous word", None),
            (chord("arrowleft", false, true), "always goes back in the desktop app", None),
            (chord("arrowright", false, true), "always goes forward in the desktop app", None),
        ]);
    }
    entries
}

/// Fixed chords no user keybinding may take, mirroring fixedShortcuts.ts.
pub fn fixed_shortcut_reason(shortcut: &Value, when_ast: Option<&Value>) -> Option<String> {
    let key = shortcut_conflict_key(shortcut);
    fixed_shortcut_entries()
        .into_iter()
        .find(|(fixed, _, fixed_when)| {
            shortcut_conflict_key(fixed) == key
                && when_nodes_can_hold_together(&[when_ast, fixed_when.as_ref()])
        })
        .map(|(fixed, reason, _)| format!("{} {reason}", format_shortcut_label(&fixed)))
}

#[derive(Clone, Debug)]
pub struct RecorderAssessment {
    pub idle: bool,
    pub problem: Option<String>,
    pub conflicts: Vec<Value>,
}

impl Default for RecorderAssessment {
    fn default() -> Self {
        Self {
            idle: true,
            problem: None,
            conflicts: Vec::new(),
        }
    }
}

impl RecorderAssessment {
    pub fn ready(&self) -> bool {
        !self.idle && self.problem.is_none()
    }
}

fn same_resolved_rule(left: &Value, right: &Value) -> bool {
    match (resolved_rule_identity(left), resolved_rule_identity(right)) {
        (Some(left), Some(right)) => left == right,
        _ => left == right,
    }
}

fn is_project_script_command(command: &str) -> bool {
    command.starts_with("script.") && command.ends_with(".run")
}

fn is_shipped_rule(defaults: &[Value], rule: &Value) -> bool {
    let Some(identity) = resolved_rule_identity(rule) else {
        return false;
    };
    defaults.iter().any(|shipped| {
        resolved_rule_identity(shipped).as_deref() == Some(identity.as_str())
    })
}

/// Upstream `evaluateRecordedShortcut` for the single-command rows Rune exposes:
/// unchanged chords are idle, fixed chords and same-command/project-script
/// collisions are hard errors, and other compatible collisions are returned so
/// saving can take the key from them.
pub fn evaluate_recorder_shortcut(
    bindings: &[Value],
    defaults: &[Value],
    shortcut: &Value,
    command: &str,
    target_when: Option<&Value>,
    replacing: Option<&Value>,
) -> RecorderAssessment {
    if replacing
        .and_then(|rule| rule.get("shortcut"))
        .is_some_and(|existing| shortcut_conflict_key(existing) == shortcut_conflict_key(shortcut))
    {
        return RecorderAssessment::default();
    }

    let label = format_shortcut_label(shortcut);
    if !shortcut_has_command_modifier(shortcut) && !shortcut_is_function_key(shortcut) {
        return RecorderAssessment {
            idle: false,
            problem: Some(if cfg!(target_os = "macos") {
                "Add ⌘, ⌥ or ⌃ to that key, or use an F-key on its own.".into()
            } else {
                "Add Ctrl or Alt to that key, or use an F-key on its own.".into()
            }),
            conflicts: Vec::new(),
        };
    }
    if let Some(reason) = fixed_shortcut_reason(shortcut, target_when) {
        return RecorderAssessment {
            idle: false,
            problem: Some(format!("{reason}. Try another.")),
            conflicts: Vec::new(),
        };
    }

    let mut candidate = serde_json::json!({
        "command": command,
        "shortcut": shortcut,
    });
    if let Some(when_ast) = target_when {
        candidate
            .as_object_mut()
            .map(|object| object.insert("whenAst".into(), when_ast.clone()));
    }
    let key = shortcut_conflict_key(shortcut);
    let mut collisions = Vec::new();
    for rule in bindings {
        if is_unassigned(rule)
            || shortcut_conflict_key(rule.get("shortcut").unwrap_or(&Value::Null)) != key
            || !when_can_hold_on_platform(rule)
        {
            continue;
        }
        if replacing.is_some_and(|replacing| same_resolved_rule(rule, replacing)) {
            continue;
        }
        if !when_nodes_can_hold_together(&[target_when, rule.get("whenAst")]) {
            continue;
        }
        // A few shipped pairs share a chord deliberately and resolve by rule
        // order; putting one back is not a user-facing collision.
        if rule.get("command").and_then(Value::as_str) != Some(command)
            && is_shipped_rule(defaults, &candidate)
            && is_shipped_rule(defaults, rule)
        {
            continue;
        }
        collisions.push(rule.clone());
    }

    if collisions
        .iter()
        .any(|rule| rule.get("command").and_then(Value::as_str) == Some(command))
    {
        return RecorderAssessment {
            idle: false,
            problem: Some(format!("{label} is already a shortcut for this command.")),
            conflicts: Vec::new(),
        };
    }
    if collisions.iter().any(|rule| {
        rule.get("command")
            .and_then(Value::as_str)
            .map(is_project_script_command)
            .unwrap_or(false)
    }) {
        return RecorderAssessment {
            idle: false,
            problem: Some(format!(
                "{label} already runs a project script. Change it from the project's scripts first."
            )),
            conflicts: Vec::new(),
        };
    }
    RecorderAssessment {
        idle: false,
        problem: None,
        conflicts: collisions,
    }
}

fn same_shortcut_modifiers(left: &Value, right: &Value) -> bool {
    bool_field(left, "modKey") == bool_field(right, "modKey")
        && bool_field(left, "metaKey") == bool_field(right, "metaKey")
        && bool_field(left, "ctrlKey") == bool_field(right, "ctrlKey")
        && bool_field(left, "altKey") == bool_field(right, "altKey")
        && bool_field(left, "shiftKey") == bool_field(right, "shiftKey")
}

fn when_editor_key(rule: &Value) -> Value {
    rule.get("whenAst").cloned().unwrap_or(Value::Null)
}

/// Groups a numbered family only when every member has the same number of
/// visible bindings and each slot uses the matching digit with identical
/// modifiers and scope. An unassigned family is uniform too: it has zero slots.
pub fn numbered_family_rule_groups(
    bindings: &[Value],
    commands: &[&str],
) -> Option<Vec<Vec<Value>>> {
    if commands.is_empty() {
        return None;
    }
    let by_member: Vec<Vec<&Value>> = commands
        .iter()
        .map(|command| visible_rules_for_command(bindings, command))
        .collect();
    let slot_count = by_member.first().map(Vec::len).unwrap_or_default();
    if by_member.iter().any(|rules| rules.len() != slot_count) {
        return None;
    }
    let mut groups = Vec::new();
    for slot in 0..slot_count {
        let Some(lead) = by_member.first().and_then(|rules| rules.get(slot)).copied() else {
            return None;
        };
        let mut group = Vec::new();
        for (member_index, member_rules) in by_member.iter().enumerate() {
            let Some(rule) = member_rules.get(slot).copied() else {
                return None;
            };
            let expected_key = (member_index + 1).to_string();
            let Some(shortcut) = rule.get("shortcut") else {
                return None;
            };
            if shortcut.get("key").and_then(Value::as_str) != Some(expected_key.as_str())
                || !same_shortcut_modifiers(shortcut, lead.get("shortcut").unwrap_or(&Value::Null))
                || when_editor_key(rule) != when_editor_key(lead)
            {
                return None;
            }
            group.push(rule.clone());
        }
        groups.push(group);
    }
    Some(groups)
}

fn shortcut_with_number_key(shortcut: &Value, digit: usize) -> Value {
    let mut next = shortcut.clone();
    if let Some(object) = next.as_object_mut() {
        object.insert("key".into(), serde_json::json!(digit.to_string()));
    }
    next
}

/// Numbered-family recording evaluates the whole 1–9 binding set rather than
/// only the physical digit used to choose the modifier combination.
pub fn evaluate_numbered_recorder_shortcut(
    bindings: &[Value],
    defaults: &[Value],
    shortcut: &Value,
    commands: &[String],
    target_when: Option<&Value>,
    replacing: &[Value],
) -> RecorderAssessment {
    if replacing.len() == commands.len() && !replacing.is_empty() {
        let unchanged = replacing.iter().enumerate().all(|(index, rule)| {
            let candidate = shortcut_with_number_key(shortcut, index + 1);
            rule.get("shortcut")
                .is_some_and(|existing| shortcut_conflict_key(existing) == shortcut_conflict_key(&candidate))
        });
        if unchanged {
            return RecorderAssessment::default();
        }
    }

    let key = shortcut.get("key").and_then(Value::as_str).unwrap_or_default();
    if !key.bytes().all(|byte| (b'1'..=b'9').contains(&byte)) || key.len() != 1 {
        return RecorderAssessment {
            idle: false,
            problem: Some("Hold the modifiers and press a number key.".into()),
            conflicts: Vec::new(),
        };
    }
    if !shortcut_has_command_modifier(shortcut) && !shortcut_is_function_key(shortcut) {
        return RecorderAssessment {
            idle: false,
            problem: Some(if cfg!(target_os = "macos") {
                "Add ⌘, ⌥ or ⌃ to that key, or use an F-key on its own.".into()
            } else {
                "Add Ctrl or Alt to that key, or use an F-key on its own.".into()
            }),
            conflicts: Vec::new(),
        };
    }
    let mut collisions: Vec<Value> = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        let candidate_shortcut = shortcut_with_number_key(shortcut, index + 1);
        if let Some(reason) = fixed_shortcut_reason(&candidate_shortcut, target_when) {
            return RecorderAssessment {
                idle: false,
                problem: Some(format!("{reason}. Try another.")),
                conflicts: Vec::new(),
            };
        }
        let mut candidate = serde_json::json!({
            "command": command,
            "shortcut": candidate_shortcut,
        });
        if let Some(when_ast) = target_when {
            candidate
                .as_object_mut()
                .map(|object| object.insert("whenAst".into(), when_ast.clone()));
        }
        let candidate_key = shortcut_conflict_key(&candidate_shortcut);
        for rule in bindings {
            if is_unassigned(rule)
                || shortcut_conflict_key(rule.get("shortcut").unwrap_or(&Value::Null)) != candidate_key
                || !when_can_hold_on_platform(rule)
            {
                continue;
            }
            if replacing.iter().any(|replaced| same_resolved_rule(rule, replaced)) {
                continue;
            }
            if !when_nodes_can_hold_together(&[target_when, rule.get("whenAst")]) {
                continue;
            }
            if rule.get("command").and_then(Value::as_str) != Some(command.as_str())
                && is_shipped_rule(defaults, &candidate)
                && is_shipped_rule(defaults, rule)
            {
                continue;
            }
            if !collisions.iter().any(|existing| same_resolved_rule(existing, rule)) {
                collisions.push(rule.clone());
            }
        }
    }

    if collisions.iter().any(|rule| {
        rule.get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| commands.iter().any(|row_command| row_command == command))
    }) {
        return RecorderAssessment {
            idle: false,
            problem: Some(format!(
                "{} is already a shortcut for this command.",
                format_shortcut_label(shortcut)
            )),
            conflicts: Vec::new(),
        };
    }
    if collisions.iter().any(|rule| {
        rule.get("command")
            .and_then(Value::as_str)
            .map(is_project_script_command)
            .unwrap_or(false)
    }) {
        return RecorderAssessment {
            idle: false,
            problem: Some(format!(
                "{} already runs a project script. Change it from the project's scripts first.",
                format_shortcut_label(shortcut)
            )),
            conflicts: Vec::new(),
        };
    }
    RecorderAssessment {
        idle: false,
        problem: None,
        conflicts: collisions,
    }
}

/// Other commands whose custom bindings sit on this command's shipped chord.
/// Resetting the row removes these first, except project scripts, which keep
/// winning because they are owned by their project.
pub fn reset_takeover_rules(bindings: &[Value], defaults: &[Value], command: &str) -> Vec<Value> {
    let own_identities: Vec<String> = bindings
        .iter()
        .filter(|rule| rule.get("command").and_then(Value::as_str) == Some(command))
        .filter_map(resolved_rule_identity)
        .collect();
    let mut takeovers: Vec<Value> = Vec::new();
    for shipped in defaults.iter().filter(|rule| {
        rule.get("command").and_then(Value::as_str) == Some(command) && when_can_hold_on_platform(rule)
    }) {
        let Some(shortcut) = shipped.get("shortcut") else {
            continue;
        };
        let key = shortcut_conflict_key(shortcut);
        for rule in bindings {
            if is_unassigned(rule)
                || shortcut_conflict_key(rule.get("shortcut").unwrap_or(&Value::Null)) != key
                || !when_can_hold_on_platform(rule)
                || !when_nodes_can_hold_together(&[shipped.get("whenAst"), rule.get("whenAst")])
            {
                continue;
            }
            if resolved_rule_identity(rule).is_some_and(|identity| own_identities.contains(&identity)) {
                continue;
            }
            if rule.get("command").and_then(Value::as_str) != Some(command)
                && is_shipped_rule(defaults, shipped)
                && is_shipped_rule(defaults, rule)
            {
                continue;
            }
            if rule
                .get("command")
                .and_then(Value::as_str)
                .map(is_project_script_command)
                .unwrap_or(false)
            {
                continue;
            }
            if !takeovers.iter().any(|existing| same_resolved_rule(existing, rule)) {
                takeovers.push(rule.clone());
            }
        }
    }
    takeovers
}

pub fn command_matches_defaults(current: &[Value], defaults: &[Value], command: &str) -> bool {
    let current_ids: Vec<String> = current
        .iter()
        .filter(|rule| rule.get("command").and_then(Value::as_str) == Some(command))
        .filter_map(resolved_rule_identity)
        .collect();
    let default_ids: Vec<String> = defaults
        .iter()
        .filter(|rule| rule.get("command").and_then(Value::as_str) == Some(command))
        .filter_map(resolved_rule_identity)
        .collect();
    let mut current_ids = current_ids;
    let mut default_ids = default_ids;
    current_ids.sort();
    default_ids.sort();
    current_ids == default_ids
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


    #[test]
    fn shortcut_capture_uses_platform_mod_semantics() {
        let ev = key_event('y', true, false, true);
        let shortcut = shortcut_from_event(&ev).expect("captured shortcut");
        assert_eq!(shortcut.get("key").and_then(Value::as_str), Some("y"));
        if cfg!(target_os = "macos") {
            assert_eq!(shortcut.get("modKey").and_then(Value::as_bool), Some(false));
        } else {
            assert_eq!(shortcut.get("modKey").and_then(Value::as_bool), Some(true));
            assert_eq!(shortcut.get("ctrlKey").and_then(Value::as_bool), Some(false));
        }
        assert!(shortcut_has_command_modifier(&shortcut));
        assert!(keybinding_value_from_shortcut(&shortcut).is_some());
    }

    #[test]
    fn encoder_round_trips_when_scoped_rule() {
        let rule = json!({
            "command":"sidebar.toggle",
            "shortcut":{"key":"b","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true},
            "whenAst":{"type":"not","node":{"type":"identifier","name":"terminalFocus"}}
        });
        let encoded = encode_keybinding_rule(&rule).expect("encoded rule");
        assert_eq!(encoded.get("command").and_then(Value::as_str), Some("sidebar.toggle"));
        assert_eq!(encoded.get("when").and_then(Value::as_str), Some("!terminalFocus"));
        assert_eq!(encoded.get("key").and_then(Value::as_str), Some("mod+b"));
    }

    #[test]
    fn conflict_detection_respects_platform_when_conditions() {
        let ctrl_binding = json!({
            "command":"one",
            "shortcut":{"key":"k","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false},
            "whenAst":{"type":"not","node":{"type":"identifier","name":"isMac"}}
        });
        let mac_binding = json!({
            "command":"two",
            "shortcut":{"key":"k","metaKey":true,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":false},
            "whenAst":{"type":"identifier","name":"isMac"}
        });
        let shortcut = if cfg!(target_os = "macos") {
            json!({"key":"k","metaKey":true,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":false})
        } else {
            json!({"key":"k","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false})
        };
        let bindings = [ctrl_binding, mac_binding];
        let assessment = evaluate_recorder_shortcut(&bindings, &[], &shortcut, "target", None, None);
        assert!(!assessment.conflicts.is_empty());
    }


    #[test]
    fn fixed_copy_chord_is_rejected() {
        let shortcut = json!({"key":"c","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true});
        assert!(fixed_shortcut_reason(&shortcut, None).is_some());
    }

    #[test]
    fn terminal_search_fixed_chord_respects_when_overlap() {
        let shortcut = json!({"key":"f","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true});
        let outside_terminal = json!({"type":"not","node":{"type":"identifier","name":"terminalFocus"}});
        assert!(fixed_shortcut_reason(&shortcut, None).is_some());
        assert!(fixed_shortcut_reason(&shortcut, Some(&outside_terminal)).is_none());
    }


    fn resolved(command: &str, key: &str, when: Option<Value>) -> Value {
        let mut rule = json!({
            "command": command,
            "shortcut": {"key":key,"metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true},
        });
        if let Some(when) = when {
            rule.as_object_mut().unwrap().insert("whenAst".into(), when);
        }
        rule
    }

    #[test]
    fn recorder_unchanged_shortcut_is_idle() {
        let existing = resolved("sidebar.toggle", "b", None);
        let shortcut = existing.get("shortcut").unwrap().clone();
        let assessment = evaluate_recorder_shortcut(&[existing.clone()], &[existing.clone()], &shortcut, "sidebar.toggle", None, Some(&existing));
        assert!(assessment.idle);
        assert!(!assessment.ready());
    }

    #[test]
    fn recorder_rejects_duplicate_on_same_command() {
        let existing = resolved("sidebar.search", "k", None);
        let shortcut = existing.get("shortcut").unwrap().clone();
        let assessment = evaluate_recorder_shortcut(&[existing], &[], &shortcut, "sidebar.search", None, None);
        assert_eq!(assessment.problem, Some(format!("{} is already a shortcut for this command.", format_shortcut_label(&shortcut))));
        assert!(!assessment.ready());
    }

    #[test]
    fn recorder_takes_cross_command_conflict_but_rejects_project_script() {
        let shortcut = json!({"key":"y","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":true,"modKey":false});
        let mut other = json!({"command":"other.command","shortcut":shortcut.clone()});
        let assessment = evaluate_recorder_shortcut(&[other.clone()], &[], &shortcut, "sidebar.toggle", None, None);
        assert!(assessment.ready());
        assert_eq!(assessment.conflicts.len(), 1);
        other.as_object_mut().unwrap().insert("command".into(), json!("script.build.run"));
        let assessment = evaluate_recorder_shortcut(&[other], &[], &shortcut, "sidebar.toggle", None, None);
        assert!(assessment.problem.is_some_and(|problem| problem.contains("project script")));
    }

    #[test]
    fn reset_takeovers_exclude_project_scripts() {
        let shipped = resolved("sidebar.toggle", "b", None);
        let custom = resolved("other.command", "b", None);
        let script = resolved("script.build.run", "b", None);
        let takeovers = reset_takeover_rules(&[custom.clone(), script], std::slice::from_ref(&shipped), "sidebar.toggle");
        assert_eq!(takeovers.len(), 1);
        assert!(same_resolved_rule(&takeovers[0], &custom));
    }

    #[test]
    fn numbered_family_groups_uniform_rules_and_empty_families() {
        let commands = (1..=9).map(|number| format!("thread.jump.{number}")).collect::<Vec<_>>();
        let command_refs = commands.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(numbered_family_rule_groups(&[], &command_refs), Some(Vec::new()));
        let rules = commands
            .iter()
            .enumerate()
            .map(|(index, command)| resolved(command, &(index + 1).to_string(), None))
            .collect::<Vec<_>>();
        let groups = numbered_family_rule_groups(&rules, &command_refs).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 9);
    }

    #[test]
    fn numbered_family_explodes_when_modifiers_or_counts_differ() {
        let commands = (1..=9).map(|number| format!("space.jump.{number}")).collect::<Vec<_>>();
        let command_refs = commands.iter().map(String::as_str).collect::<Vec<_>>();
        let mut rules = commands
            .iter()
            .enumerate()
            .map(|(index, command)| resolved(command, &(index + 1).to_string(), None))
            .collect::<Vec<_>>();
        assert!(numbered_family_rule_groups(&rules, &command_refs).is_some());
        rules[4]
            .pointer_mut("/shortcut/shiftKey")
            .map(|shift| *shift = json!(true));
        assert!(numbered_family_rule_groups(&rules, &command_refs).is_none());
        rules.pop();
        assert!(numbered_family_rule_groups(&rules, &command_refs).is_none());
    }

    #[test]
    fn numbered_recorder_checks_every_digit_and_ignores_replaced_members() {
        let commands = (1..=9).map(|number| format!("thread.jump.{number}")).collect::<Vec<_>>();
        let replacing = commands
            .iter()
            .enumerate()
            .map(|(index, command)| resolved(command, &(index + 1).to_string(), None))
            .collect::<Vec<_>>();
        let mut recorded = replacing[0].get("shortcut").unwrap().clone();
        recorded
            .as_object_mut()
            .unwrap()
            .insert("key".into(), json!("a"));
        let assessment = evaluate_numbered_recorder_shortcut(
            &replacing,
            &replacing,
            &recorded,
            &commands,
            None,
            &replacing,
        );
        assert!(assessment.idle);
        let recorded = replacing[0].get("shortcut").unwrap().clone();

        let mut new_shortcut = recorded.clone();
        new_shortcut
            .as_object_mut()
            .unwrap()
            .insert("altKey".into(), json!(true));
        let mut external = resolved("other.command", "7", None);
        let mut external_shortcut = external.get("shortcut").unwrap().clone();
        external_shortcut
            .as_object_mut()
            .unwrap()
            .insert("altKey".into(), json!(true));
        external
            .as_object_mut()
            .unwrap()
            .insert("shortcut".into(), external_shortcut);
        let mut bindings = replacing.clone();
        bindings.push(external);
        let assessment = evaluate_numbered_recorder_shortcut(
            &bindings,
            &replacing,
            &new_shortcut,
            &commands,
            None,
            &replacing,
        );
        assert!(assessment.ready());
        assert_eq!(assessment.conflicts.len(), 1);
        assert_eq!(
            assessment.conflicts[0].get("command").and_then(Value::as_str),
            Some("other.command")
        );
    }

    #[test]
    fn numbered_recorder_requires_a_number_key() {
        let commands = (1..=9).map(|number| format!("thread.jump.{number}")).collect::<Vec<_>>();
        let shortcut = json!({"key":"a","metaKey":false,"ctrlKey":false,"shiftKey":false,"altKey":false,"modKey":true});
        let assessment = evaluate_numbered_recorder_shortcut(&[], &[], &shortcut, &commands, None, &[]);
        assert_eq!(assessment.problem.as_deref(), Some("Hold the modifiers and press a number key."));
    }

    #[test]
    fn physical_digit_aliases_shifted_number_for_recorder_and_dispatch() {
        let ev = key_event('#', true, true, false);
        let shortcut = shortcut_from_event_with_physical(&ev, Some(PhysicalKeyCode::Digit3))
            .expect("physical digit shortcut");
        assert_eq!(shortcut.get("key").and_then(Value::as_str), Some("3"));
        assert_eq!(shortcut.get("shiftKey").and_then(Value::as_bool), Some(true));

        let rule = json!({
            "command":"threadTab.jump.3",
            "shortcut":{"key":"3","metaKey":false,"ctrlKey":true,"shiftKey":true,"altKey":false,"modKey":false},
        });
        assert_eq!(
            resolve_command_with_physical(&[rule.clone()], &ev, Some(PhysicalKeyCode::Digit3), &|_| false).as_deref(),
            Some("threadTab.jump.3")
        );
        assert_eq!(resolve_command_with_physical(&[rule], &ev, None, &|_| false), None);
    }

    #[test]
    fn typed_ascii_letter_wins_over_physical_position() {
        let ev = key_event('a', true, false, false);
        let shortcut = shortcut_from_event_with_physical(&ev, Some(PhysicalKeyCode::KeyQ))
            .expect("typed letter shortcut");
        assert_eq!(shortcut.get("key").and_then(Value::as_str), Some("a"));
        let q_rule = json!({"command":"physical.q","shortcut":{"key":"q","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false}});
        let a_rule = json!({"command":"typed.a","shortcut":{"key":"a","metaKey":false,"ctrlKey":true,"shiftKey":false,"altKey":false,"modKey":false}});
        assert_eq!(
            resolve_command_with_physical(&[a_rule, q_rule], &ev, Some(PhysicalKeyCode::KeyQ), &|_| false).as_deref(),
            Some("typed.a")
        );
    }

    #[test]
    fn shifted_punctuation_remains_matchable_alongside_physical_alias() {
        let ev = key_event('#', true, true, false);
        let rule = json!({"command":"literal.hash","shortcut":{"key":"#","metaKey":false,"ctrlKey":true,"shiftKey":true,"altKey":false,"modKey":false}});
        assert!(matches_shortcut_with_physical(&rule, &ev, Some(PhysicalKeyCode::Digit3)));
    }

    #[test]
    fn altgr_typed_character_is_reported_as_caution() {
        if cfg!(target_os = "macos") {
            return;
        }
        let ev = key_event('@', true, false, true);
        let shortcut = json!({"key":"2"});
        assert_eq!(typed_character_from_event(&ev, &shortcut).as_deref(), Some("@"));

        let same = key_event('2', true, false, true);
        assert_eq!(typed_character_from_event(&same, &shortcut), None);

        let shifted = key_event('@', true, true, true);
        assert_eq!(typed_character_from_event(&shifted, &shortcut), None);
    }

}
