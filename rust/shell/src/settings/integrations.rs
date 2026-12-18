//! Scoped grants for external agents. The one-time setup command lives only in
//! the open setup panel. Permanent client configurations use the serve launcher.
use super::{action_row, connectors, set_card, set_subhead, settings_caption, settings_row};
use crate::{
    El, Kit, ShellState, TextEdit, col,
    commands::{self, ShellCommand},
    row, text, type_,
    ws_client::Client,
};
use chrono::{DateTime, Local, Utc};
use rune::{AppHandle, Tx};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::Arc,
    time::{Duration, Instant},
};

const OPTIONAL: [(&str, &str, &str); 5] = [
    (
        "tasks:read-project",
        "Read other project tasks",
        "Without this permission, the agent can read only tasks it creates.",
    ),
    (
        "tasks:message",
        "Send follow-up messages",
        "The agent can message tasks it creates. “Read other project tasks” adds all eligible tasks in allowed projects, or every project if “Access all of Synara” is on.",
    ),
    (
        "runtime:local",
        "Use the shared local checkout",
        "High impact. Tasks may modify the checkout you are actively using instead of an isolated worktree.",
    ),
    (
        "runtime:full-access",
        "Run without approval prompts",
        "High impact. The external agent may start full-access execution without asking you to approve tool actions.",
    ),
    (
        "computer:control",
        "Computer control",
        "High impact. Tasks may drive this Mac's screen — observe, click, type, menus, clipboard. Every computer action still asks for your approval.",
    ),
];

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Agent {
    integration_id: String,
    name: String,
    project_scope: String,
    allowed_projects: Vec<Project>,
    capabilities: Vec<String>,
    created_at: String,
    expires_at: String,
    last_used_at: Option<String>,
    paired_at: Option<String>,
    revoked_at: Option<String>,
    stdio: Value,
}

#[derive(Clone, Deserialize)]
struct Project {
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Setup {
    integration: Agent,
    setup_command: Option<String>,
    pairing_expires_at: Option<String>,
}

fn expired(date: &str) -> bool {
    DateTime::parse_from_rfc3339(date).is_ok_and(|t| t <= Utc::now())
}

fn date(value: &str) -> String {
    DateTime::parse_from_rfc3339(value)
        .map(|d| {
            d.with_timezone(&Local)
                .format("%b %-d, %Y %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| "Never".into())
}

impl Agent {
    fn status(&self, setup: bool) -> &'static str {
        if self.revoked_at.is_some() {
            "Revoked"
        } else if expired(&self.expires_at) {
            "Expired"
        } else if self.last_used_at.is_some() {
            "Connected"
        } else if self.paired_at.is_none() {
            "Waiting for pairing"
        } else if setup {
            "Paired — waiting for first use"
        } else {
            "Paired — not used yet"
        }
    }

    fn projects(&self) -> String {
        if self.project_scope == "all" {
            return "All projects, including future ones".into();
        }
        if self.allowed_projects.is_empty() {
            return "No projects".into();
        }
        self.allowed_projects
            .iter()
            .map(|p| p.title.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Default)]
pub(crate) struct State {
    form: Form,
    rows: Vec<Agent>,
    setup: Option<Setup>,
    manual: bool,
    loaded: bool,
    busy: bool,
    epoch: u64,
    next_poll: Option<Instant>,
    error: Option<String>,
}

struct Form {
    name: TextEdit,
    all: bool,
    selected: BTreeSet<String>,
    advanced: bool,
    permissions: BTreeSet<&'static str>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            name: TextEdit::new("Coding agent"),
            all: true,
            selected: Default::default(),
            advanced: false,
            permissions: Default::default(),
        }
    }
}

impl Form {
    fn payload(&self) -> Value {
        let mut capabilities = vec!["projects:read", "tasks:create", "tasks:wait", "tasks:read"];
        for (key, ..) in OPTIONAL {
            if self.permissions.contains(key) {
                capabilities.push(key);
            }
        }
        let mut input = json!({"name":self.name.text.trim(),"expiresInDays":30,
            "projectScope": if self.all {"all"} else {"selected"}, "capabilities":capabilities});
        if !self.all {
            input["projectIds"] = json!(self.selected);
        }
        input
    }
}

enum Action {
    List,
    Create(Value),
    Refresh(String),
    Revoke(String),
}
pub(crate) struct Request {
    epoch: u64,
    action: Action,
}

fn send(s: &mut ShellState, action: Action) {
    let state = &mut s.integrations;
    if state.busy {
        return;
    }
    state.busy = true;
    state.next_poll = None;
    if !matches!(action, Action::List) {
        state.error = None;
    }
    commands::send(ShellCommand::Integrations(Request {
        epoch: state.epoch,
        action,
    }));
}

impl Request {
    pub(crate) fn execute(self, client: Option<Arc<Client>>, handle: &AppHandle<ShellState>) {
        let (method, payload) = match &self.action {
            Action::List => ("server.listExternalMcpIntegrations", json!({})),
            Action::Create(data) => ("server.createExternalMcpIntegration", data.clone()),
            Action::Refresh(id) => (
                "server.refreshExternalMcpPairing",
                json!({"integrationId":id}),
            ),
            Action::Revoke(id) => (
                "server.revokeExternalMcpIntegration",
                json!({"integrationId":id}),
            ),
        };
        let result = client
            .ok_or_else(|| "Server disconnected.".to_string())
            .and_then(|client| client.call_result(method, payload))
            .and_then(|v| v.ok_or_else(|| "Missing server confirmation.".to_string()));
        handle.update(move |s, tx| {
            let state = &mut s.integrations;
            if state.epoch != self.epoch {
                return;
            }
            state.busy = false;
            state.loaded = true;
            let list = matches!(self.action, Action::List);
            let outcome =
                result.and_then(|value| {
                    match self.action {
                        Action::List => {
                            state.rows = serde_json::from_value(value)
                                .map_err(|_| "Could not load connected agents.")?;
                            if let Some(setup) = &mut state.setup {
                                if let Some(agent) = state.rows.iter().find(|row| {
                                    row.integration_id == setup.integration.integration_id
                                }) {
                                    setup.integration = agent.clone();
                                    if agent.paired_at.is_some() || agent.revoked_at.is_some() {
                                        setup.setup_command = None;
                                    }
                                } else {
                                    state.setup = None;
                                }
                            }
                        }
                        Action::Create(_) | Action::Refresh(_) => {
                            state.setup = Some(
                                serde_json::from_value(value)
                                    .map_err(|_| "Could not load the setup details.")?,
                            );
                            state.form.permissions.remove("tasks:message");
                            state.manual = false;
                        }
                        Action::Revoke(id) => {
                            if state
                                .setup
                                .as_ref()
                                .is_some_and(|v| v.integration.integration_id == id)
                            {
                                state.setup = None;
                            }
                        }
                    }
                    Ok(())
                });
            if let Err(error) = outcome {
                state.error = Some(error);
            } else if !list {
                send(s, Action::List);
                return;
            }
            if state.setup.is_some() {
                let interval = Duration::from_secs(2);
                state.next_poll = Some(Instant::now() + interval);
                tx.wake_after(interval);
            }
        });
    }
}

pub(crate) fn poll(s: &mut ShellState, tx: &mut Tx) -> bool {
    let state = &mut s.integrations;
    if s.surface != "settings" || s.settings_section != "integrations" {
        if state.loaded || state.busy {
            *state = State {
                epoch: state.epoch.wrapping_add(1),
                ..Default::default()
            };
        }
        return false;
    }
    if state.busy {
        return false;
    }
    if state.loaded {
        let Some(at) = state.next_poll else {
            return false;
        };
        if let Some(wait) = at.checked_duration_since(Instant::now()) {
            tx.wake_after(wait);
            return false;
        }
    }
    send(s, Action::List);
    true
}

pub(super) fn toggle(
    k: &Kit,
    label: &str,
    description: &str,
    checked: bool,
    action: impl Fn(&mut ShellState) + 'static,
) -> El {
    let mut content = col().grow(1.).min_w(0.).gap(3.).child(
        text(label.to_owned())
            .font(type_::body())
            .color(k.c.text_base),
    );
    if !description.is_empty() {
        content = content.child(
            text(description.to_owned())
                .w_full()
                .wrap()
                .font(type_::body())
                .color(k.c.text_muted),
        );
    }
    row().w_full().items_center().gap(10.).child(content).child(
        rune_kit::Switch::new(checked)
            .label(label)
            .hide_label()
            .on_toggle(action)
            .build(k),
    )
}

fn form_rows(s: &ShellState, k: &Kit) -> Vec<El> {
    let form = &s.integrations.form;
    let mut rows = vec![
        row()
            .w_full()
            .items_center()
            .gap(12.)
            .child(text("Name").font(type_::body()).color(k.c.text_base))
            .child(connectors::field(
                k,
                "Connection name",
                &form.name,
                |s| &mut s.integrations.form.name,
                false,
            )),
        toggle(
            k,
            "Access all of Synara",
            "The agent can discover and work in every project, including creating and following Synara tasks.",
            form.all,
            |s| {
                s.integrations.form.all = !s.integrations.form.all;
            },
        ),
    ];
    if !form.all {
        for project in &s.projects {
            let id = project.id.clone();
            rows.push(toggle(
                k,
                &project.name,
                "",
                form.selected.contains(&id),
                move |s| {
                    let selected = &mut s.integrations.form.selected;
                    if !selected.remove(&id) {
                        selected.insert(id.clone());
                    }
                },
            ));
        }
        if s.projects.is_empty() {
            rows.push(settings_caption("No projects are available.", k));
        }
    }
    rows.push(action_row("Advanced permissions","Optional access for existing tasks, shared checkouts, or execution without approvals. The safe defaults are recommended.", if form.advanced {"Hide"} else {"Review"},k,false,|s|s.integrations.form.advanced=!s.integrations.form.advanced));
    if form.advanced {
        for (key, label, description) in OPTIONAL {
            rows.push(toggle(
                k,
                label,
                description,
                form.permissions.contains(key),
                move |s| {
                    let permissions = &mut s.integrations.form.permissions;
                    if !permissions.remove(key) {
                        permissions.insert(key);
                    }
                },
            ));
        }
    }
    let disabled = s.integrations.busy
        || form.name.text.trim().is_empty()
        || (!form.all && form.selected.is_empty());
    rows.push(action_row(
        "Create connection",
        "The connection lasts 30 days and can be revoked at any time.",
        "Create connection",
        k,
        disabled,
        |s| {
            send(s, Action::Create(s.integrations.form.payload()));
        },
    ));
    rows
}

fn quote(value: &str) -> String {
    if cfg!(windows) {
        return format!("'{}'", value.replace("'", "''"));
    }
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@%+=,-".contains(&b))
    {
        value.into()
    } else {
        format!("'{}'", value.replace("'", "'\"'\"'"))
    }
}

fn command(stdio: &Value, codex: bool) -> String {
    let mut parts = if codex {
        vec!["codex", "mcp", "add"]
    } else {
        vec!["claude", "mcp", "add", "--scope", "user"]
    };
    parts.push("synara-external");
    let mut args = parts.into_iter().map(quote).collect::<Vec<_>>();
    if let Some(env) = stdio["env"].as_object() {
        for (key, value) in env {
            args.push(quote(if codex { "--env" } else { "-e" }));
            args.push(quote(&format!(
                "{key}={}",
                value.as_str().unwrap_or_default()
            )));
        }
    }
    args.push(quote("--"));
    args.push(quote(stdio["command"].as_str().unwrap_or_default()));
    args.extend(
        stdio["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(quote),
    );
    format!(
        "{}{}",
        if cfg!(windows) { "& " } else { "" },
        args.join(" ")
    )
}

fn configuration(stdio: &Value) -> String {
    serde_json::to_string_pretty(&json!({"mcpServers":{"synara-external":stdio}}))
        .unwrap_or_default()
}

fn setup_prompt(setup: &Setup) -> String {
    let stdio = &setup.integration.stdio;
    let pairing = match &setup.setup_command {
        Some(command) if setup.integration.paired_at.is_none() => format!(
            "Step 1 — Pair this computer. Run this exact command in a shell. It exchanges a one-time code (valid for about 10 minutes) for a private credential stored on this computer; no secret ever goes into your MCP configuration:\n\n{command}"
        ),
        _ => "Step 1 — Pairing is already completed on this computer. Skip it.".into(),
    };
    format!(
        "Connect this coding agent to Synara via MCP. Complete every step yourself, in order, and report what happened.\n\n{pairing}\n\nStep 2 — Register Synara as a stdio MCP server named \"synara-external\" in your own configuration, using whichever mechanism your app supports:\n\nIf you are Codex, run: {}\nIf you are Claude Code, run: {}\nFor any other MCP app, merge this into its MCP configuration:\n{}\n\nStep 3 — Verify. Reload your MCP servers if needed, then call the \"synara_overview\" tool and summarize the projects, providers, and permissions it returns.",
        command(stdio, true),
        command(stdio, false),
        configuration(stdio)
    )
}

fn example(agent: &Agent) -> String {
    let first = agent
        .allowed_projects
        .first()
        .filter(|_| agent.project_scope != "all");
    let task=match first {
        Some(p)=>format!("Use Synara to create a new task in the project named {}.",json!(p.title)),
        None=>"Use Synara to create a new task: call synara_overview first, pick the most relevant project, and tell me which one you chose.".into(),
    };
    format!(
        "{task} First inspect Synara's capabilities and choose an exact available provider and model; do not guess model names. Use an isolated managed worktree and approval-required execution. Goal: [DESCRIBE THE WORK]. Wait for the task to finish, then read the result and summarize it for me."
    )
}

fn copy(s: &mut ShellState, value: String) {
    commands::send(ShellCommand::CopyText(value));
    s.integrations.error = None;
}

fn preview(key: &str, heading: El, value: String, max_height: f32, k: &Kit) -> El {
    col().w_full().gap(12.).child(heading).child(
        col()
            .key(format!("{key}-scroll"))
            .w_full()
            .max_h(max_height)
            .scroll(Default::default())
            .radius(8.)
            .border(1., k.c.border_base)
            .fill(k.c.text_base.alpha(0.02))
            .px(12.)
            .py(12.)
            .child(
                text(value)
                    .key(key.to_owned())
                    .w_full()
                    .wrap()
                    .font(type_::mono_caption())
                    .color(k.c.text_base),
            ),
    )
}

fn setup_rows(setup: &Setup, state: &State, k: &Kit) -> Vec<El> {
    let agent = &setup.integration;
    let id = agent.integration_id.clone();
    let paired = agent.paired_at.is_some();
    let unavailable = agent.revoked_at.is_some() || expired(&agent.expires_at);
    let timed_out = !paired && setup.pairing_expires_at.as_deref().is_none_or(expired);
    let status = agent.status(true);
    let mut rows = Vec::new();
    if unavailable {
        rows.push(action_row(
            status,
            "This connection is no longer active.",
            "Revoke and start over",
            k,
            state.busy,
            move |s| send(s, Action::Revoke(id.clone())),
        ));
    } else if paired {
        rows.push(action_row(
            status,
            "Paired. The prompt now covers only registration and verification.",
            "Done",
            k,
            false,
            close,
        ));
    } else if timed_out {
        rows.push(action_row(
            "Pairing code expired",
            "Issue a fresh code without replacing this connection.",
            "Resume pairing",
            k,
            state.busy,
            move |s| send(s, Action::Refresh(id.clone())),
        ));
        rows.push(action_row("Setup", "", "Back", k, false, close));
    } else {
        rows.push(settings_row(
            status,
            &format!("Expires {}", date(&agent.expires_at)),
            k,
        ));
    }
    let prompt = action_row(
        "1. Give your agent this prompt",
        "Copy the prompt and paste it into the agent you want to connect.",
        "Copy setup prompt",
        k,
        unavailable || timed_out,
        |s| {
            if let Some(setup) = &s.integrations.setup {
                copy(s, setup_prompt(setup));
            }
        },
    );
    rows.push(preview(
        "external-setup-prompt",
        prompt,
        setup_prompt(setup),
        256.,
        k,
    ));
    rows.push(action_row(
        "Set up by hand instead",
        "For apps without a terminal or chat, like Claude Desktop.",
        if state.manual { "Hide" } else { "Show" },
        k,
        false,
        |s| s.integrations.manual = !s.integrations.manual,
    ));
    if state.manual {
        if !paired {
            let pairing = action_row(
                "Pairing command",
                "Run in Terminal.",
                "Copy pairing command",
                k,
                unavailable || timed_out,
                |s| {
                    if let Some(command) = s
                        .integrations
                        .setup
                        .as_ref()
                        .and_then(|v| v.setup_command.clone())
                    {
                        copy(s, command);
                    }
                },
            );
            rows.push(preview(
                "external-pair-command",
                pairing,
                setup.setup_command.clone().unwrap_or_default(),
                96.,
                k,
            ));
        }
        let config = action_row(
            "MCP configuration (JSON)",
            "",
            "Copy configuration",
            k,
            unavailable,
            |s| {
                if let Some(setup) = &s.integrations.setup {
                    copy(s, configuration(&setup.integration.stdio));
                }
            },
        );
        rows.push(preview(
            "external-config",
            config,
            configuration(&agent.stdio),
            192.,
            k,
        ));
    }
    let verification = if paired && agent.last_used_at.is_some() {
        "Connection verified by Synara."
    } else {
        "Synara will show Connected after the agent makes its first request."
    };
    let trial = action_row(
        "2. Try it",
        &format!(
            "Open a new chat in the agent you just connected and send it a task.\n{verification}"
        ),
        "Copy example prompt",
        k,
        unavailable || !paired,
        |s| {
            if let Some(setup) = &s.integrations.setup {
                copy(s, example(&setup.integration));
            }
        },
    );
    rows.push(if paired {
        preview("external-example", trial, example(agent), 192., k)
    } else {
        trial
    });
    rows
}

fn close(s: &mut ShellState) {
    s.integrations.setup = None;
    s.integrations.next_poll = None;
    s.integrations.manual = false;
}

fn connected_row(agent: &Agent, k: &Kit, busy: bool) -> El {
    let id = agent.integration_id.clone();
    let mut permissions = vec!["Create and follow its own tasks"];
    for (key, label, _) in OPTIONAL {
        if agent.capabilities.iter().any(|c| c == key) {
            permissions.push(label);
        }
    }
    let detail = format!(
        "{}\nProjects  {}\nPermissions  {}\nCreated {} · Last used {} · Expires {}",
        agent.status(false),
        agent.projects(),
        permissions.join(" · "),
        date(&agent.created_at),
        date(agent.last_used_at.as_deref().unwrap_or("")),
        date(&agent.expires_at)
    );
    let mut content = col()
        .key(format!("agent-{id}"))
        .w_full()
        .gap(6.)
        .child(
            text(agent.name.clone())
                .font(type_::body())
                .color(k.c.text_base),
        )
        .child(
            text(detail)
                .w_full()
                .wrap()
                .font(type_::body())
                .color(k.c.text_muted),
        );
    if agent.revoked_at.is_none() && !expired(&agent.expires_at) {
        let selected = agent.clone();
        let label = if agent.paired_at.is_some() {
            "Continue setup"
        } else {
            "Resume pairing"
        };
        content = content.child(
            row()
                .gap(8.)
                .child(
                    crate::motion::text_button(format!("resume-{id}"), label, label, k)
                        .disabled(busy)
                        .on_press(move |s: &mut ShellState| {
                            if selected.paired_at.is_some() {
                                s.integrations.manual = false;
                                s.integrations.setup = Some(Setup {
                                    integration: selected.clone(),
                                    setup_command: None,
                                    pairing_expires_at: None,
                                });
                                send(s, Action::List);
                            } else {
                                send(s, Action::Refresh(selected.integration_id.clone()));
                            }
                        }),
                )
                .child(
                    crate::motion::text_button(format!("revoke-{id}"), "Revoke", "Revoke", k)
                        .disabled(busy)
                        .on_press(move |s: &mut ShellState| send(s, Action::Revoke(id.clone()))),
                ),
        );
    }
    content
}

pub(super) fn panel(s: &ShellState, k: &Kit, scale: f32) -> El {
    let state = &s.integrations;
    let mut body = col().key("sb-integrations").gap(4.);
    if let Some(message) = &state.error {
        body = body.child(action_row(
            "Connection error",
            message,
            "Refresh",
            k,
            state.busy,
            |s| send(s, Action::List),
        ));
    }
    let (heading, rows) = match &state.setup {
        Some(setup) => (
            format!("Connect {}", setup.integration.name),
            setup_rows(setup, state, k),
        ),
        None => ("Connect a coding agent".into(), form_rows(s, k)),
    };
    body = body
        .child(set_subhead(&heading, k))
        .child(set_card("sb-int-main", k, scale, rows));
    let mut agents = state
        .rows
        .iter()
        .map(|agent| connected_row(agent, k, state.busy))
        .collect::<Vec<_>>();
    if agents.is_empty() {
        agents.push(settings_row(
            if !state.loaded {
                "Loading connections…"
            } else {
                "No connected agents"
            },
            "",
            k,
        ));
    }
    body.child(set_subhead("Connected agents", k))
        .child(set_card("sb-int-agents", k, scale, agents))
}
