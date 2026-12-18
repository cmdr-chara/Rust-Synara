//! Account identity and runtime settings. Only editable, non-secret values
//! enter the view model. The command worker merges changes into a fresh snapshot.
use super::{integrations, set_card, set_row_action, set_subhead, settings_caption};
use crate::{
    El, Kit, ShellState, TextEdit, col,
    commands::{ShellCommand, send},
    row,
    state::ProviderAccountOption as Account,
    text, type_,
    ws_client::Client,
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const FIELDS: &[&str] = &[
    "displayName",
    "homePath",
    "configDir",
    "shadowHomePath",
    "agentDir",
    "profileDir",
    "cliAlias",
    "binaryPath",
    "secureStorageDir",
    "apiEndpoint",
    "serverUrl",
];

type Snapshot = HashMap<String, Value>;

fn legacy_id(account: &Account, settings: &Value) -> Option<usize> {
    if account.provider != "codex" || account.is_default {
        return None;
    }
    settings["providers"]["codex"]["accounts"]
        .as_array()?
        .iter()
        .position(|item| {
            item["id"]
                .as_str()
                .is_some_and(|id| crate::codex_account_instance_id(id) == account.instance_id)
        })
}

pub(crate) fn snapshot(settings: &Value, accounts: &[Account]) -> Snapshot {
    accounts
        .iter()
        .map(|a| {
            let instance = &settings["providerInstances"][&a.instance_id];
            let config = if a.is_default {
                &settings["providers"][&a.provider]
            } else {
                &instance["config"]
            };
            let legacy =
                legacy_id(a, settings).map(|i| &settings["providers"]["codex"]["accounts"][i]);
            let mut values = json!({
                "experimentalWebSockets":config["experimentalWebSockets"] == true,
                "accentColor": a.accent_color,
            });
            for &key in FIELDS {
                let value = match (legacy, key) {
                    (Some(item), "displayName") if instance[key].is_null() => &item["label"],
                    (Some(item), "homePath" | "shadowHomePath") => &item[key],
                    (_, "displayName") => &instance[key],
                    _ => &config[key],
                };
                values[key] = json!(value.as_str().unwrap_or_default());
            }
            (a.instance_id.clone(), values)
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct State {
    values: Snapshot,
    selected: Option<Account>,
    fields: HashMap<&'static str, TextEdit>,
    advanced: bool,
    dirty: Map<String, Value>,
    due: Option<Instant>,
}

impl State {
    pub(crate) fn sync(&mut self, values: Snapshot) {
        self.values = values;
        if let Some(account) = &self.selected {
            let Some(current) = self.values.get(&account.instance_id) else {
                self.selected = None;
                self.dirty.clear();
                self.due = None;
                return;
            };
            for (&key, field) in &mut self.fields {
                let value = current[key].as_str().unwrap_or_default();
                if !self.dirty.contains_key(key) && !field.focused && field.text != value {
                    *field = TextEdit::new(value);
                }
            }
        }
    }

    pub(super) fn open(&mut self, account: &Account) {
        let Some(current) = self.values.get(&account.instance_id) else {
            return;
        };
        self.fields = FIELDS
            .iter()
            .map(|&key| {
                (
                    key,
                    TextEdit::new(current[key].as_str().unwrap_or_default()),
                )
            })
            .collect();
        self.selected = Some(account.clone());
        self.advanced = false;
    }

    fn flush(&mut self) {
        self.due = None;
        if let Some(account) = &self.selected {
            if !self.dirty.is_empty() {
                send(ShellCommand::UpdateAccount(Update {
                    account: account.clone(),
                    changes: std::mem::take(&mut self.dirty),
                }));
            }
        }
    }

    fn close(&mut self) {
        self.flush();
        self.selected = None;
        self.fields.clear();
    }
}

pub(crate) fn poll(s: &mut ShellState, tx: &mut rune::Tx) {
    let editor = &mut s.account_editor;
    if editor.selected.is_none() {
        return;
    }
    if s.surface != "settings" || s.settings_section != "accounts" {
        editor.close();
    } else if let Some(at) = editor.due {
        if let Some(wait) = at.checked_duration_since(Instant::now()) {
            tx.wake_after(wait);
        } else {
            editor.flush();
        }
    }
}

pub(crate) struct Update {
    account: Account,
    changes: Map<String, Value>,
}

impl Update {
    fn patch(mut self, settings: &Value) -> Result<Value, String> {
        let account = &self.account;
        let id = &account.instance_id;
        let provider = &account.provider;
        let instance = &settings["providerInstances"][id];
        let legacy = legacy_id(account, settings);
        if (!account.is_default && legacy.is_none() || !instance.is_null())
            && instance["driver"] != *provider
        {
            return Err("The account has changed or was removed.".into());
        }
        let mut patch = json!({});
        let mut row = json!({"driver":provider});
        let mut config = instance["config"].as_object().cloned().unwrap_or_default();
        if let Some(i) = legacy {
            let mut accounts = settings["providers"]["codex"]["accounts"].clone();
            for (field, key) in [
                ("displayName", "label"),
                ("homePath", "homePath"),
                ("shadowHomePath", "shadowHomePath"),
            ] {
                if let Some(value) = self.changes.remove(field) {
                    accounts[i][key] = value;
                    if field == "displayName" && instance.get(field).is_some() {
                        row[field] = accounts[i][key].clone();
                    }
                    // Identity belongs to the legacy row. A stale explicit path
                    // makes the runtime refuse the derived account.
                    if field != "displayName" && config.remove(field).is_some() {
                        row["config"] = json!(config);
                    }
                }
            }
            if accounts != settings["providers"]["codex"]["accounts"] {
                patch["providers"]["codex"]["accounts"] = accounts;
            }
        }
        for key in ["displayName", "accentColor"] {
            if let Some(value) = self.changes.remove(key) {
                row[key] = value;
            }
        }
        if !self.changes.is_empty() {
            if account.is_default {
                patch["providers"][provider] = Value::Object(self.changes);
            } else {
                config.extend(self.changes);
                row["config"] = Value::Object(config);
            }
        }
        if row.get("config").is_some()
            || row.get("displayName").is_some()
            || row.get("accentColor").is_some()
        {
            patch["providerInstances"][id] = row;
        }
        Ok(patch)
    }

    pub(crate) fn save(self, client: &Client) -> Result<(), String> {
        let settings = client
            .call_result("server.getSettings", json!({}))?
            .ok_or("Settings unavailable")?;
        let patch = self.patch(&settings)?;
        client.call_result("server.updateSettings", patch)?;
        Ok(())
    }
}

fn command_name(provider: &str) -> &str {
    match provider {
        "claudeAgent" => "claude",
        "cursor" => "cursor-agent",
        "antigravity" => "agy",
        other => other,
    }
}

fn normalized_alias(value: &str) -> Option<&str> {
    // Match String.trim() on aliases pasted into the Electron editor.
    let value =
        value.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
    valid_alias(value).then_some(value)
}

fn valid_alias(value: &str) -> bool {
    value.len() <= 64
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        && !crate::accounts::USER_PROVIDER_KINDS
            .iter()
            .any(|p| command_name(p) == value)
}

fn terminal_command(account: &Account, alias: &str) -> String {
    if let Some(command) = normalized_alias(alias) {
        return command.to_owned();
    }
    let id = &account.instance_id;
    let command = command_name(&account.provider);
    let mut candidate = id.as_str();
    for prefix in [
        command.to_owned(),
        command.replace('-', ""),
        account.provider.clone(),
    ] {
        if id
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(&prefix))
            && id[prefix.len()..].starts_with(['-', '_'])
        {
            candidate = &id[prefix.len() + 1..];
            break;
        }
    }
    let mut suffix = String::new();
    let mut split = false;
    for c in candidate.chars() {
        if !c.is_ascii_alphanumeric() {
            if !suffix.is_empty() && !suffix.ends_with('-') {
                suffix.push('-');
            }
        } else {
            if split && c.is_ascii_uppercase() {
                suffix.push('-');
            }
            suffix.push(c.to_ascii_lowercase());
        }
        split = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    let slug = suffix.trim_end_matches('-');
    let suffix = if account.is_default {
        "default".to_owned()
    } else if slug.is_empty() {
        id.to_lowercase()
    } else {
        slug.to_owned()
    };
    format!("{command}-{suffix}")
}

fn field(
    state: &State,
    account: &Account,
    key: &'static str,
    label: &str,
    placeholder: &str,
    k: &Kit,
) -> El {
    let input = rune::text_input(&state.fields[key], type_::body())
        .key(format!("account-{}-{key}", account.instance_id))
        .label(label.to_owned())
        .single_line()
        .placeholder(placeholder.to_owned(), k.c.text_faint)
        .on_edit(move |s: &mut ShellState| s.account_editor.fields.entry(key).or_default())
        .on_input_change(move |s: &mut ShellState, tx| {
            let state = &mut s.account_editor;
            state
                .dirty
                .insert(key.into(), json!(state.fields[key].text));
            let delay = Duration::from_millis(350);
            state.due = Some(Instant::now() + delay);
            tx.wake_after(delay);
        })
        .grow(1.)
        .h(30.)
        .color(k.c.text_base);
    col()
        .w_full()
        .gap(4.)
        .child(
            text(label.to_owned())
                .font(type_::body())
                .color(k.c.text_base),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .px(8.)
                .radius(8.)
                .border(1., k.c.border_base)
                .child(input),
        )
}

fn field_pair(left: El, right: El) -> El {
    let half = |child| col().w(0.).min_w(0.).grow(1.).child(child);
    row().w_full().gap(8.).child(half(left)).child(half(right))
}

fn set_accent(s: &mut ShellState, color: Option<&str>) {
    let state = &mut s.account_editor;
    state.dirty.insert("accentColor".into(), json!(color));
    state.flush();
}

fn accent_control(state: &State, account: &Account, k: &Kit) -> El {
    let selected = state.values[&account.instance_id]["accentColor"]
        .as_str()
        .unwrap_or_default();
    let mut colors = row().items_center().gap(6.);
    for hex in [
        "#2563eb", "#16a34a", "#ea580c", "#dc2626", "#7c3aed", "#0891b2",
    ] {
        let active = selected.eq_ignore_ascii_case(hex);
        let color = crate::theme::c(hex);
        let button = crate::el()
            .key(format!("account-accent-{hex}"))
            .role("button")
            .label(format!("Accent color {hex} for {}", account.label))
            .size(20., 20.)
            .radius(10.)
            .fill(color);
        let button = if active {
            button.border(2., k.c.text_base.alpha(0.7))
        } else {
            button
        };
        colors = colors.child(
            crate::motion::interactive_button(button, color.alpha(0.8))
                .on_press(move |s: &mut ShellState| set_accent(s, (!active).then_some(hex))),
        );
    }
    if !selected.is_empty() {
        colors = colors.child(
            crate::motion::text_button(
                "account-accent-clear".into(),
                "Clear accent color",
                "Clear",
                k,
            )
            .on_press(|s: &mut ShellState| set_accent(s, None)),
        );
    }
    col()
        .w_full()
        .gap(4.)
        .child(
            text("Accent color")
                .font(type_::body())
                .color(k.c.text_base),
        )
        .child(colors)
}

pub(super) fn panel(s: &ShellState, k: &Kit, scale: f32) -> Option<El> {
    let state = &s.account_editor;
    let account = state.selected.as_ref()?;
    let provider = account.provider.as_str();
    let label = crate::accounts::provider_display_name(provider);
    let input = |key, title: &str, hint: &str| field(state, account, key, title, hint, k);
    let mut body = col()
        .key(format!("account-editor-{}", account.instance_id))
        .gap(4.)
        .child(set_row_action(&account.label, label, "Back", k, |s| {
            s.account_editor.close()
        }))
        .child(set_subhead("Identity", k))
        .child(set_card(
            "account-identity",
            k,
            scale,
            vec![
                input("displayName", "Display name", label),
                accent_control(state, account, k),
            ],
        ))
        .child(set_subhead("Runtime", k));
    let mut rows = Vec::new();
    let alias = &state.fields["cliAlias"].text;
    let command = terminal_command(account, alias);
    if !account.is_default {
        let copy = command.clone();
        rows.push(set_row_action(
            "Terminal command",
            &command,
            "Copy",
            k,
            move |_| send(ShellCommand::CopyText(copy.clone())),
        ));
    }
    match provider {
        "codex" => {
            let home = input("homePath", "CODEX_HOME path", "~/.codex");
            if account.is_default {
                rows.push(home);
            } else {
                rows.push(field_pair(
                    home,
                    input("shadowHomePath", "Shadow auth home", "~/.codex_work"),
                ));
            }
        }
        "claudeAgent" if account.is_default => {
            rows.push(input("homePath", "Claude HOME path", "~"))
        }
        "claudeAgent" => rows.push(input(
            "configDir",
            "Claude config directory",
            "~/.claude-work",
        )),
        "pi" => rows.push(input("agentDir", "Pi agent directory", "~/.pi/agent")),
        "omp" => rows.push(input(
            "agentDir",
            "Oh My Pi agent directory",
            "~/.omp/agent",
        )),
        _ if !account.is_default => {
            if provider == "cursor" {
                rows.push(input("apiEndpoint", "Cursor API endpoint", ""));
            }
            if provider == "opencode" {
                rows.push(input("serverUrl", "OpenCode server URL", ""));
            }
            rows.push(input(
                "profileDir",
                "Profile directory",
                "Provider account directory",
            ));
        }
        _ => {}
    }
    if account.is_default {
        rows.push(set_row_action(
            "Provider options",
            label,
            "Providers",
            k,
            |s| super::select_settings_section(s, "providers"),
        ));
    } else {
        rows.push(
            crate::motion::text_button(
                "account-advanced".into(),
                "Advanced",
                if state.advanced {
                    "Advanced  ▴"
                } else {
                    "Advanced  ▾"
                },
                k,
            )
            .on_press(|s: &mut ShellState| s.account_editor.advanced = !s.account_editor.advanced),
        );
        if state.advanced {
            let mut advanced =
                col()
                    .w_full()
                    .gap(8.)
                    .child(input("cliAlias", "Command override", &command));
            let conflict = s.provider_account_options.iter().any(|other| {
                let other_alias = state
                    .values
                    .get(&other.instance_id)
                    .and_then(|v| v["cliAlias"].as_str())
                    .unwrap_or_default();
                other.instance_id != account.instance_id
                    && command == terminal_command(other, other_alias)
            });
            if !alias.is_empty() && normalized_alias(alias).is_none() {
                advanced = advanced.child(settings_caption("Use 1–64 letters, numbers, dashes, or underscores. Bare provider commands are reserved.",k));
            } else if conflict {
                advanced = advanced.child(settings_caption("This command is already assigned to another account. Choose a unique override.",k));
            }
            let binary = input(
                "binaryPath",
                &format!("{label} binary path"),
                command_name(provider),
            );
            if provider == "claudeAgent" {
                advanced = advanced
                    .child(field_pair(
                        binary,
                        input("homePath", "Claude HOME path", "~"),
                    ))
                    .child(input(
                        "secureStorageDir",
                        "Claude credential directory",
                        "Optional shared credential directory",
                    ));
            } else {
                advanced = advanced.child(binary);
            }
            if provider == "opencode" {
                let key = "experimentalWebSockets";
                let enabled = state
                    .dirty
                    .get(key)
                    .unwrap_or(&state.values[&account.instance_id][key])
                    == true;
                advanced = advanced.child(integrations::toggle(
                    k,
                    "OpenAI response WebSockets",
                    "",
                    enabled,
                    move |s| {
                        let state = &mut s.account_editor;
                        state.dirty.insert(key.into(), json!(!enabled));
                        state.flush();
                    },
                ));
            }
            rows.push(advanced);
        }
    }
    body = body.child(set_card("account-runtime", k, scale, rows));
    Some(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(settings: &Value, id: &str, changes: Value) -> Update {
        let account = crate::derive_provider_account_options(settings, &[])
            .into_iter()
            .find(|account| account.instance_id == id)
            .unwrap();
        Update {
            account,
            changes: changes.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn legacy_home_change_keeps_other_accounts_and_removes_stale_override() {
        let accounts = json!([
            {"id":"work", "homePath":"old", "accentColor":"#2563eb"},
            {"id":"other", "homePath":"other-home"}
        ]);
        let settings = json!({
            "providers":{"codex":{"accounts":accounts}},
            "providerInstances":{"codex_work":{"driver":"codex","config":{
                "homePath":"old","binaryPath":"custom"
            }}}
        });
        let edit = update(
            &settings,
            "codex_work",
            json!({"homePath":"new","cliAlias":"daily"}),
        );
        assert_eq!(edit.account.accent_color, "#2563eb");
        let patch = edit.patch(&settings).unwrap();
        let rows = &patch["providers"]["codex"]["accounts"];
        assert_eq!(rows[0]["homePath"], "new");
        assert_eq!(rows[1], accounts[1]);
        assert_eq!(
            patch["providerInstances"]["codex_work"]["config"],
            json!({"binaryPath":"custom","cliAlias":"daily"})
        );
    }

    #[test]
    fn default_identity_and_runtime_use_separate_settings() {
        let settings = json!({});
        let edit = update(
            &settings,
            "claudeAgent",
            json!({"displayName":"Personal","homePath":"home"}),
        );
        assert_eq!(
            edit.patch(&settings).unwrap(),
            json!({
                "providers":{"claudeAgent":{"homePath":"home"}},
                "providerInstances":{"claudeAgent":{"driver":"claudeAgent","displayName":"Personal"}}
            })
        );
    }

    #[test]
    fn web_socket_toggle_merges_current_config_and_rejects_removed_accounts() {
        let mut settings = json!({"providerInstances":{"opencode_team":{
            "driver":"opencode","config":{"profileDir":"team"}
        }}});
        let edit = || {
            update(
                &settings,
                "opencode_team",
                json!({"experimentalWebSockets":true}),
            )
        };
        assert!(edit().patch(&json!({})).is_err());
        let pending = edit();
        settings["providerInstances"]["opencode_team"]["config"]["cliAlias"] = json!("new-name");
        let patch = pending.patch(&settings).unwrap();
        assert_eq!(
            patch["providerInstances"]["opencode_team"]["config"],
            json!({"profileDir":"team","cliAlias":"new-name","experimentalWebSockets":true})
        );
    }
}
