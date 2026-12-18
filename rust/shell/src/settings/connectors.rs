//! MCP settings. Keep network calls off the UI thread and open the browser
//! only while the user still has the corresponding connect dialog open.
mod catalog;
mod view;
pub(crate) use view::{dialog, field, panel};

use crate::{
    ShellState,
    commands::{self, ShellCommand},
    ws_client::Client,
};
use catalog::{PRESETS, normalize};
use rune::{AppHandle, TextEdit, Tx};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct State {
    search: TextEdit,
    rows: Vec<Value>,
    proposals: Vec<Value>,
    expanded: std::collections::HashSet<String>,
    redirect: String,
    error: String,
    form: Form,
    busy: bool,
    refreshing: bool,
    loaded: bool,
    epoch: u64,
    next_poll: Option<Instant>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    #[default]
    Closed,
    Custom,
    Local,
    Stdio,
    Connect,
    Disconnect,
    Review,
    Waiting,
}

#[derive(Default)]
struct Form {
    mode: Mode,
    name: TextEdit,
    url: TextEdit,
    command: TextEdit,
    args: TextEdit,
    cwd: TextEdit,
    env: TextEdit,
    client: TextEdit,
    secret: TextEdit,
    own_app: bool,
    saved_client: bool,
    proposal: Option<Value>,
    id: String,
    error: String,
    waiting: Option<Instant>,
    previous_update: Value,
}

impl Form {
    fn open(mode: Mode) -> Self {
        Self {
            mode,
            args: TextEdit::new("[]"),
            ..Self::default()
        }
    }

    fn target(url: &str, name: &str) -> Self {
        let preset = PRESETS.iter().find(|p| p.url == url);
        Self {
            mode: Mode::Connect,
            url: TextEdit::new(url),
            name: TextEdit::new(preset.map_or(name, |p| p.name)),
            own_app: preset.is_some_and(|p| p.id == "slack"),
            ..Self::default()
        }
    }

    fn local_payload(&self) -> Result<Value, &'static str> {
        let name = self.name.text.trim();
        let command = self.command.text.trim();
        if name.is_empty() || name.encode_utf16().count() > 60 {
            return Err("Enter a name of up to 60 characters.");
        }
        if command.is_empty() {
            return Err("Enter the command.");
        }
        let args: Vec<String> = serde_json::from_str(&self.args.text)
            .map_err(|_| "Arguments must be an array of strings.")?;
        let env = self.env.text.trim();
        let env: std::collections::BTreeMap<String, String> =
            serde_json::from_str(if env.is_empty() { "{}" } else { env })
                .map_err(|_| "Environment must map names to strings.")?;
        let mut input = json!({"name":name,"command":command,"args":args,"env":env});
        if !self.cwd.text.trim().is_empty() {
            input["cwd"] = json!(self.cwd.text.trim());
        }
        Ok(input)
    }
}

pub(crate) struct Request {
    epoch: u64,
    action: Action,
}

enum Action {
    Refresh,
    Connect(Value),
    Disconnect(String),
    Resolve(Value),
}

fn active(s: &ShellState) -> bool {
    s.surface == "settings" && s.settings_section == "connectors"
}

fn request(s: &mut ShellState, action: Action) {
    let state = &mut s.connectors;
    if state.busy {
        return;
    }
    state.busy = true;
    state.refreshing = matches!(action, Action::Refresh);
    if !state.refreshing {
        state.error.clear();
        state.form.error.clear();
    }
    commands::send(ShellCommand::Connectors(Request {
        epoch: state.epoch,
        action,
    }));
}

pub(super) fn refresh(s: &mut ShellState) {
    request(s, Action::Refresh);
}

pub(super) fn choose(s: &mut ShellState, index: usize) {
    let preset = &PRESETS[index];
    s.connectors.form = Form::target(preset.url, preset.name);
}

fn close(s: &mut ShellState) {
    if !s.connectors.busy || s.connectors.refreshing {
        s.connectors.form = Form::default();
        s.connectors.next_poll = Some(Instant::now() + Duration::from_secs(5));
    }
}

pub(crate) fn key(s: &mut ShellState, event: &rune::KeyEvent) -> Option<bool> {
    if !active(s) {
        return None;
    }
    if s.connectors.form.mode != Mode::Closed {
        if event.key == rune::Key::Escape {
            close(s);
            return Some(true);
        }
        return Some(false);
    }
    if s.connectors.search.focused
        && !s.connectors.search.text.is_empty()
        && event.key == rune::Key::Escape
    {
        s.connectors.search = TextEdit::default();
        return Some(true);
    }
    None
}

fn submit(s: &mut ShellState) {
    if s.connectors.busy {
        return;
    }
    let form = &mut s.connectors.form;
    let action = match form.mode {
        Mode::Local | Mode::Custom => {
            match normalize(&form.url.text) {
                Err(code) => form.error = match code {
                    "required" => "Enter the server URL.",
                    "too-long" => "The URL is too long.",
                    "https-required" => {
                        "Use https:// for public servers. HTTP is allowed only for loopback hosts (localhost, 127.0.0.0/8, or ::1)."
                    }
                    "credentials" => "Remove the user name or password from the URL.",
                    "public-host" => "Use the server's public address.",
                    _ => "Enter a full URL, like https://mcp.example.com/mcp.",
                }
                .into(),
                Ok((url, name)) => {
                    if form.mode == Mode::Local && !catalog::loopback(&url) {
                        form.error = "Use a loopback address for a local server.".into();
                    } else {
                        *form = Form::target(&url, &name);
                    }
                }
            }
            return;
        }
        Mode::Stdio => match form.local_payload() {
            Ok(value) => Action::Connect(value),
            Err(error) => {
                form.error = error.into();
                return;
            }
        },
        Mode::Connect => {
            let url = &form.url.text;
            let mut input = json!({"url":url,"name":form.name.text});
            if let Some(preset) = PRESETS.iter().find(|p| p.url == url) {
                input["presetId"] = json!(preset.id);
            }
            if form.own_app && !form.saved_client {
                if form.client.text.trim().is_empty() {
                    form.error = "Enter the client ID.".into();
                    return;
                }
                input["clientId"] = json!(form.client.text.trim());
                if !form.secret.text.trim().is_empty() {
                    input["clientSecret"] = json!(form.secret.text.trim());
                }
            }
            form.previous_update = s
                .connectors
                .rows
                .iter()
                .find(|r| r["url"] == url.as_str())
                .map(|r| r["updatedAt"].clone())
                .unwrap_or(Value::Null);
            if let Some(proposal) = &form.proposal {
                input["proposalId"] = proposal["proposalId"].clone();
                input["resolution"] = json!("accepted");
                Action::Resolve(input)
            } else {
                Action::Connect(input)
            }
        }
        Mode::Review => {
            let Some(proposal) = &form.proposal else {
                return;
            };
            Action::Resolve(json!({"proposalId":proposal["proposalId"],"resolution":"accepted"}))
        }
        Mode::Disconnect => Action::Disconnect(form.id.clone()),
        _ => return,
    };
    request(s, action);
}

pub(crate) fn execute(
    client: Option<Arc<Client>>,
    handle: &AppHandle<ShellState>,
    request: Request,
) {
    let call = |tag: &str, payload| {
        client
            .as_ref()
            .ok_or("Server disconnected.")?
            .call_result(tag, payload)?
            .ok_or_else(|| "Missing server confirmation.".to_string())
    };
    let refresh = matches!(request.action, Action::Refresh);
    let mut proposals = Vec::new();
    let result = match request.action {
        Action::Refresh => call("server.listMcpConnectors", json!({})).and_then(|rows| {
            let entries = call("server.listMcpConnectorProposals", json!({}))?;
            proposals = entries
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["state"] == "pending")
                .cloned()
                .collect();
            Ok(rows)
        }),
        Action::Resolve(input) => call("server.resolveMcpConnectorProposal", input),
        Action::Connect(input) => call("server.connectMcpConnector", input),
        Action::Disconnect(id) => call("server.disconnectMcpConnector", json!({"connectorId":id})),
    };
    let setup = refresh
        .then(|| call("server.getMcpConnectorSetup", json!({})).ok())
        .flatten();
    handle.update(move |s, tx| {
        if s.connectors.epoch != request.epoch {
            return;
        }
        let visible = active(s);
        let state = &mut s.connectors;
        state.busy = false;
        state.refreshing = false;
        state.loaded = true;
        if refresh && state.form.mode != Mode::Waiting {
            state.next_poll = Some(Instant::now() + Duration::from_secs(5));
            tx.wake_after(Duration::from_secs(5));
        }
        if let Some(url) = setup.as_ref().and_then(|v| v["redirectUrl"].as_str()) {
            state.redirect = url.to_owned();
        }
        let result = match result {
            Ok(v) => v,
            Err(error) => {
                if state.form.mode == Mode::Closed || refresh {
                    state.error = error;
                } else {
                    if error.contains("mcp-connector-client-required") {
                        state.form.own_app = true;
                        state.form.saved_client = false;
                        state.form.error = "This server requires your own OAuth app.".into();
                        return;
                    }
                    state.form.error = error;
                }
                return;
            }
        };
        if refresh {
            state.error.clear();
            state.proposals = proposals;
            state.rows = result.as_array().cloned().unwrap_or_default();
            if state.form.mode == Mode::Waiting
                && state.rows.iter().any(|r| {
                    r["url"] == state.form.url.text
                        && r["status"] != "needs-auth"
                        && (state.form.previous_update.is_null()
                            || r["updatedAt"] != state.form.previous_update)
                })
            {
                close(s);
            }
        } else if let Some(url) = result["authorizationUrl"].as_str() {
            if !visible {
                close(s);
                return;
            }
            if !matches!(
                url::Url::parse(url)
                    .map(|u| u.scheme().to_owned())
                    .as_deref(),
                Ok("https" | "http")
            ) || tx.open_url(url).is_err()
            {
                state.form.error = "Unable to open the sign-in page.".into();
                return;
            }
            state.form.secret = TextEdit::default();
            state.form.mode = Mode::Waiting;
            state.form.waiting = Some(Instant::now());
            state.next_poll = Some(Instant::now() + Duration::from_secs(1));
            tx.wake_after(Duration::from_secs(1));
        } else {
            close(s);
            self::refresh(s);
        }
    });
}

pub(crate) fn poll(s: &mut ShellState, tx: &mut Tx) -> bool {
    if !active(s) {
        if s.connectors.loaded || s.connectors.busy || s.connectors.form.mode != Mode::Closed {
            s.connectors = State {
                epoch: s.connectors.epoch.wrapping_add(1),
                ..Default::default()
            };
        }
        return false;
    }
    let state = &mut s.connectors;
    if !state.loaded && !state.busy {
        refresh(s);
        return true;
    }
    let Some(deadline) = state.next_poll else {
        return false;
    };
    if state
        .form
        .waiting
        .is_some_and(|at| at.elapsed() >= Duration::from_secs(600))
    {
        state.form.mode = Mode::Connect;
        state.form.waiting = None;
        state.form.error = "The sign-in timed out. Start again.".into();
        state.next_poll = None;
        return true;
    }
    if Instant::now() >= deadline && !state.busy {
        state.next_poll = Some(Instant::now() + Duration::from_secs(2));
        refresh(s);
        tx.wake_after(Duration::from_secs(2));
        return true;
    }
    tx.wake_after(
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(250)),
    );
    false
}
