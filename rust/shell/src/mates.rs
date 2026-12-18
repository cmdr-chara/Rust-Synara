//! The roster stream and the selected coordinator's ordinary thread stream
//! have separate lifetimes. Neither owns the selection in the main workspace.
use crate::{
    commands::{self, ShellCommand},
    state::MessageRow,
    ws_client::Client,
    ShellState,
};
use rune::{AppHandle, TextEdit};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

mod view;
pub(super) use view::{create, pick, settings, surface};

#[derive(Default)]
pub(crate) struct State {
    settings: Value,
    gate: Option<String>,
    signed_in: bool,
    granted: bool,
    runtime: String,
    interaction: String,
    pub online: bool,
    watching: bool,
    epoch: u64,
    initialized: bool,
    in_settings: bool,
    roster: Vec<Value>,
    tasks: Vec<Value>,
    cards: Vec<Value>,
    delegations: Vec<Value>,
    selected: String,
    thread: Option<String>,
    drafts: HashMap<String, TextEdit>,
    messages: Vec<MessageRow>,
    pub interactions: crate::interactions::Interactions,
    working: bool,
    pending: Option<String>,
    error: String,
    editor: Option<view::Editor>,
    activity: bool,
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn name(bot: &Value) -> &str {
    if bot["kind"] == "main" {
        "SynMate"
    } else {
        bot["name"].as_str().unwrap_or_default()
    }
}

fn upsert(items: &mut Vec<Value>, entry: &Value) {
    let key = |v: &Value| v["id"].as_str().unwrap_or_default().to_owned();
    if let Some(old) = items.iter_mut().find(|v| key(v) == key(entry)) {
        *old = entry.clone();
    } else {
        items.push(entry.clone());
    }
}

impl State {
    pub fn active(&self) -> Option<&Value> {
        self.roster.iter().find(|v| v["id"] == self.selected)
    }

    pub fn editing(&self) -> bool {
        self.editor.is_some()
    }

    pub fn model_name(&self) -> &str {
        self.active()
            .and_then(|bot| bot["modelSelection"]["model"].as_str())
            .unwrap_or("Choose model")
    }

    pub fn name(&self) -> String {
        self.active().map(name).unwrap_or("SynMate").into()
    }

    pub fn visible_thread(&self) -> Option<&String> {
        self.thread.as_ref().filter(|_| self.watching)
    }

    pub fn detail(&mut self, id: &str, detail: &Value) {
        if self.visible_thread().map(String::as_str) != Some(id) || detail["thread"]["id"] != id {
            return;
        }
        let thread = &detail["thread"];
        self.runtime = thread["runtimeMode"]
            .as_str()
            .unwrap_or("approval-required")
            .into();
        self.interaction = thread["interactionMode"]
            .as_str()
            .unwrap_or("default")
            .into();
        self.messages = commands::detail_message_rows(detail);
        self.working = crate::state::thread_is_working(detail);
        self.interactions.sync(&detail["thread"]);
    }

    fn event(&mut self, event: &Value) {
        match event["type"].as_str().unwrap_or_default() {
            "snapshot" => {
                let snap = &event["snapshot"];
                self.settings = snap["settings"].clone();
                self.roster = rows(&snap["bots"]).to_vec();
                self.tasks = rows(&snap["tasks"]).to_vec();
                self.cards = rows(&snap["cards"]).to_vec();
                self.delegations = rows(&snap["delegations"]).to_vec();
            }
            "settings-updated" => self.settings = event["settings"].clone(),
            "bot-upserted" => {
                let bot = &event["bot"];
                if self.roster.iter().any(|item| {
                    item["id"] == bot["id"] && item["revision"].as_u64() > bot["revision"].as_u64()
                }) {
                    return;
                }
                upsert(&mut self.roster, bot);
            }
            "bot-removed" => {
                if let Some(id) = self
                    .roster
                    .iter()
                    .find(|bot| bot["id"] == event["botId"])
                    .and_then(|bot| bot["threadId"].as_str())
                {
                    self.drafts.remove(id);
                }
                self.roster.retain(|bot| bot["id"] != event["botId"]);
                self.tasks.retain(|task| task["botId"] != event["botId"]);
            }
            "cards-updated" => self.cards = rows(&event["cards"]).to_vec(),
            "delegation-upserted" => upsert(&mut self.delegations, &event["delegation"]),
            "task-upserted" => {
                let task = &event["task"];
                if let Some(old) = self
                    .tasks
                    .iter_mut()
                    .find(|v| v["task"]["id"] == task["id"])
                {
                    if old["task"]["revision"].as_i64() <= task["revision"].as_i64() {
                        old["task"] = task.clone();
                    }
                } else {
                    self.tasks
                        .insert(0, json!({"botId":event["botId"],"task":task}));
                }
            }
            _ => return,
        }
        self.roster.sort_by_cached_key(|bot| {
            (
                bot["kind"] != "main",
                bot["pinned"] != true,
                name(bot).to_lowercase(),
            )
        });
    }

    fn select(&mut self, id: &str) -> bool {
        let Some(bot) = self
            .roster
            .iter()
            .find(|bot| bot["id"] == id)
            .or_else(|| self.roster.first())
        else {
            self.thread = None;
            self.selected.clear();
            self.messages.clear();
            self.interactions = Default::default();
            return true;
        };
        self.selected = bot["id"].as_str().unwrap_or_default().to_owned();
        let thread = bot["threadId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if thread == self.thread {
            return false;
        }
        self.thread = thread;
        self.runtime.clear();
        self.interaction.clear();
        self.messages.clear();
        self.interactions = Default::default();
        self.working = false;
        self.activity = false;
        if let Some(thread) = &self.thread {
            self.drafts.entry(thread.clone()).or_default();
        }
        true
    }
}

fn select(s: &mut ShellState, id: &str) {
    if s.mates.select(id) {
        commands::sync_thread_streams(s);
    }
}

fn gated(s: &ShellState) -> bool {
    s.mates.gate.is_some()
}

pub(super) fn disconnect(s: &mut ShellState) {
    s.mates.online = false;
    poll(s);
}

pub(super) fn poll(s: &mut ShellState) -> bool {
    let active =
        s.surface == "synbot" || (s.surface == "settings" && s.settings_section == "synbot");
    let watch = active && s.mates.online;
    let in_settings = s.surface == "settings";
    let signed_in = s.account_state == "signed-in";
    let granted = s.billing_access == "granted";
    let account_changed = signed_in != s.mates.signed_in || granted != s.mates.granted;
    if watch == s.mates.watching
        && !(watch && (account_changed || s.mates.in_settings != in_settings))
    {
        return false;
    }
    let state = &mut s.mates;
    state.in_settings = in_settings;
    state.signed_in = signed_in;
    state.granted = granted;
    state.gate = None;
    state.watching = watch;
    state.settings = Value::Null;
    state.pending = None;
    state.epoch += 1;
    state.initialized = false;
    state.error.clear();
    state.thread = None;
    state.messages.clear();
    state.interactions = Default::default();
    state.roster.clear();
    state.tasks.clear();
    state.cards.clear();
    state.delegations.clear();
    s.mates_intro_open = false;
    if s.surface != "synbot" || account_changed {
        state.editor = None;
    }
    commands::send(ShellCommand::WatchMates(watch.then_some(state.epoch)));
    commands::sync_thread_streams(s);
    true
}

pub(crate) fn watch(
    client: Arc<Client>,
    handle: &AppHandle<ShellState>,
    epoch: u64,
) -> Option<(Arc<Client>, String)> {
    const TAG: &str = "bots.subscribe";
    let (request, rx) = client.request(TAG, json!({}))?;
    let result = (client.clone(), request.clone());
    let handle = handle.clone();
    std::thread::spawn(move || {
        let (_, result) = client.read_stream_result(TAG, request, rx, |events| {
            handle.update(move |s, _| {
                if s.mates.epoch != epoch {
                    return;
                }
                for event in events {
                    s.mates.event(&event);
                }
                if !s.mates.in_settings {
                    let current = s.mates.selected.clone();
                    select(s, &current);
                }
                if !s.mates.initialized {
                    s.mates.initialized = true;
                    if s.surface == "synbot" && !s.mates.roster.iter().any(|v| v["kind"] == "main")
                    {
                        dispatch(s, "bots.ensureMain", json!({}));
                    }
                    s.mates_intro_open = s.surface == "synbot" && !crate::mates_intro_seen();
                }
            });
        });
        handle.update(move |s, _| {
            if s.mates.epoch == epoch {
                let (code, message) = result
                    .err()
                    .unwrap_or_else(|| ("disconnected".into(), "Mates disconnected.".into()));
                s.mates.gate = Some(code);
                s.mates.error = message;
                s.mates.roster.clear();
                s.mates.editor = None;
                s.mates.initialized = false;
                s.mates_intro_open = false;
                select(s, "");
            }
        });
    });
    Some(result)
}

pub(crate) struct Action {
    id: String,
    tag: &'static str,
    payload: Value,
    epoch: u64,
}

fn dispatch(s: &mut ShellState, tag: &'static str, payload: Value) {
    if s.mates.pending.is_some() || !s.mates.watching || gated(s) {
        return;
    }
    let id = uuid::Uuid::new_v4().to_string();
    s.mates.pending = Some(id.clone());
    s.mates.error.clear();
    commands::send(ShellCommand::MateAction(Action {
        id,
        tag,
        payload,
        epoch: s.mates.epoch,
    }));
}

pub(crate) fn execute(client: Option<Arc<Client>>, handle: &AppHandle<ShellState>, action: Action) {
    let result = client
        .ok_or_else(|| "Server disconnected.".to_string())
        .and_then(|client| client.call_result(action.tag, action.payload.clone()));
    handle.update(move |s, _| {
        if s.mates.pending.as_ref() != Some(&action.id) {
            return;
        }
        s.mates.pending = None;
        if action.tag == "orchestration.dispatchCommand" && result.is_ok() {
            let id = action.payload["threadId"].as_str().unwrap_or_default();
            if let Some(draft) = s.mates.drafts.get_mut(id) {
                if action.payload["message"]["text"] == draft.text {
                    *draft = Default::default();
                }
            }
        }
        if s.mates.epoch != action.epoch {
            return;
        }
        match result {
            Err(message) => s.mates.error = message,
            Ok(Some(bot))
                if matches!(
                    action.tag,
                    "bots.create" | "bots.update" | "bots.ensureMain"
                ) =>
            {
                let id = bot["id"].as_str().unwrap_or_default().to_owned();
                s.mates.event(&json!({"type":"bot-upserted","bot":bot}));
                if action.tag != "bots.ensureMain" && !s.mates.in_settings {
                    s.mates.editor = None;
                }
                if action.tag != "bots.ensureMain" || s.mates.selected.is_empty() {
                    select(s, &id);
                }
            }
            Ok(Some(settings)) if action.tag == "bots.updateSettings" => {
                s.mates.settings = settings
            }
            Ok(_) if action.tag == "bots.remove" => {
                s.mates
                    .event(&json!({"type":"bot-removed","botId":action.payload["id"]}));
                s.mates.editor = None;
                select(s, "");
            }
            _ => {}
        }
    });
}
