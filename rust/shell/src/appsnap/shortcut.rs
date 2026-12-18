use serde_json::{json, Value};

#[derive(serde::Deserialize)]
pub(crate) struct Chord {
    pub(super) modifier: String,
    pub(super) key: String,
}

const SPECIAL: &[(&str, &str)] = &[
    ("Space", " "),
    ("Enter", "enter"),
    ("Tab", "tab"),
    ("Escape", "escape"),
    ("ArrowUp", "arrowup"),
    ("ArrowDown", "arrowdown"),
    ("ArrowLeft", "arrowleft"),
    ("ArrowRight", "arrowright"),
];

impl Chord {
    pub(super) fn from_binding(binding: &Value) -> Result<Self, String> {
        let modifiers = [
            ("modKey", "command"),
            ("ctrlKey", "control"),
            ("altKey", "option"),
            ("shiftKey", "shift"),
        ];
        let mut active = modifiers.iter().filter(|(flag, _)| binding[*flag] == true);
        let Some((_, modifier)) = active.next().filter(|_| active.next().is_none()) else {
            return Err("Choose exactly one modifier and one other key.".into());
        };
        let raw = binding["key"].as_str().unwrap_or_default();
        let key = match raw.as_bytes() {
            [b'a'..=b'z'] => format!("Key{}", raw.to_ascii_uppercase()),
            [b'0'..=b'9'] => format!("Digit{raw}"),
            _ => SPECIAL
                .iter()
                .find(|(_, value)| *value == raw)
                .ok_or("Choose a letter, digit, arrow, Space, Return, Tab or Esc.")?
                .0
                .to_string(),
        };
        Ok(Self {
            modifier: modifier.to_string(),
            key,
        })
    }
    fn key_name(&self) -> Option<String> {
        if let Some(ch) = self
            .key
            .strip_prefix("Key")
            .filter(|s| matches!(s.as_bytes(), [b'A'..=b'Z']))
        {
            return Some(ch.to_ascii_lowercase());
        }
        if let Some(digit) = self
            .key
            .strip_prefix("Digit")
            .filter(|s| matches!(s.as_bytes(), [b'0'..=b'9']))
        {
            return Some(digit.into());
        }
        SPECIAL
            .iter()
            .find(|(key, _)| *key == self.key)
            .map(|(_, raw)| raw.to_string())
    }
    pub(super) fn validate(&self, rules: &[Value]) -> Result<rune::Shortcut, String> {
        if let Some(message) = shortcut_conflict(&self.modifier, &self.key) {
            return Err(message);
        }
        let modifier = match self.modifier.as_str() {
            "command" => "cmd",
            "control" => "ctrl",
            "option" => "alt",
            _ => return Err("Unsupported shortcut modifier.".into()),
        };
        let key = self.key_name().ok_or("Unsupported shortcut key.")?;
        let binding = json!({"key":key,"modKey":modifier=="cmd","ctrlKey":modifier=="ctrl","altKey":modifier=="alt"});
        let id = crate::keybindings::shortcut_conflict_key(&binding);
        if let Some(rule) = rules
            .iter()
            .find(|r| crate::keybindings::shortcut_conflict_key(&r["shortcut"]) == id)
        {
            return Err(format!(
                "Already used by {}.",
                rule["command"].as_str().unwrap_or("Synara")
            ));
        }
        let key = if key == " " {
            "space"
        } else {
            key.strip_prefix("arrow").unwrap_or(&key)
        };
        format!("{modifier}+{key}")
            .parse()
            .map_err(|_| "Shortcut unavailable.".to_string())
    }
    pub(super) fn label(&self) -> String {
        let modifier = match self.modifier.as_str() {
            "command" => "⌘ Command",
            "control" => "⌃ Control",
            "option" => "⌥ Option",
            _ => "Unsupported",
        };
        let key = match self.key.as_str() {
            "Enter" => "Return",
            "Escape" => "Esc",
            "ArrowUp" => "↑",
            "ArrowDown" => "↓",
            "ArrowLeft" => "←",
            "ArrowRight" => "→",
            other => other
                .strip_prefix("Key")
                .or_else(|| other.strip_prefix("Digit"))
                .unwrap_or(other),
        };
        format!("{modifier} + {key}")
    }
}

pub(crate) fn shortcut_conflict(modifier: &str, key: &str) -> Option<String> {
    let label = key.strip_prefix("Key").unwrap_or(key);
    match modifier {
        "shift" => Some("⇧ combinations are used for typing and text selection — combine with ⌘, ⌃ or ⌥ instead.".into()),
        "control" => {
            let action = match key {
                "KeyC" => "interrupts the running program",
                "KeyD" => "ends input",
                "KeyZ" => "suspends the running program",
                _ => return None,
            };
            Some(format!("⌃ {label} {action} in every terminal."))
        }
        "command" => {
            let action = match key {
                "KeyA" => "Select All",
                "KeyC" => "Copy",
                "KeyF" => "Find",
                "KeyH" => "Hide",
                "KeyM" => "Minimize",
                "KeyN" => "New",
                "KeyO" => "Open",
                "KeyP" => "Print",
                "KeyQ" => "Quit",
                "KeyS" => "Save",
                "KeyT" => "New Tab",
                "KeyV" => "Paste",
                "KeyW" => "Close Window",
                "KeyX" => "Cut",
                "KeyZ" => "Undo",
                "Space" => return Some("macOS uses ⌘ Space for Spotlight.".into()),
                "Tab" => return Some("macOS uses ⌘ Tab to switch apps.".into()),
                _ => return None,
            };
            Some(format!("⌘ {label} is {action} in almost every app."))
        }
        _ => None,
    }
}
