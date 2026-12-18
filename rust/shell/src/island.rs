//! Mirror the inbox and the one chat opened on the macOS island.
mod host;
mod projection;
#[cfg(test)]
mod tests;
pub(crate) use projection::{chat_text, label};

use crate::{
    commands::{self, ShellCommand},
    interactions::Interactions,
    ShellState,
};
use rune::{AppHandle, Tx};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::mpsc::SyncSender,
    time::{Duration, Instant},
};

fn billing_enabled() -> bool {
    option_env!("VITE_SYNARA_BILLING_ENABLED") == Some("1")
        || option_env!("VITE_SYNARA_BILLING_SANDBOX") == Some("1")
}

pub(super) fn needs_alto(s: &ShellState) -> bool {
    !entitled(s, billing_enabled())
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) launch: Option<(PathBuf, AppHandle<ShellState>)>,
    generation: u64,
    pipe: Option<SyncSender<Value>>,
    ready: bool,
    pub(crate) online: bool,
    docking: Option<(String, Instant)>,
    retry: Option<Instant>,
    failures: u8,
    next_billing: Option<Instant>,
    pub(crate) dirty: bool,
    snapshot: Value,
    chat: Option<projection::Chat>,
    pub(crate) interactions: Interactions,
}

impl State {
    pub(crate) fn thread(&self) -> Option<&String> {
        self.chat.as_ref().map(|chat| &chat.id)
    }

    pub(crate) fn supported(&self) -> bool {
        self.launch.is_some()
    }

    pub(crate) fn ready(&self) -> bool {
        self.ready
    }

    fn send(&self, command: Value) -> bool {
        self.ready
            && self
                .pipe
                .as_ref()
                .is_some_and(|pipe| pipe.try_send(command).is_ok())
    }

    pub(crate) fn dock(&mut self, id: &str) {
        if self.send(json!({"type":"chat-open","threadId":id})) {
            self.docking = Some((id.into(), Instant::now()));
        }
    }
}

pub(crate) fn initialize(mut state: ShellState, handle: AppHandle<ShellState>) -> ShellState {
    state.island.launch = host::helper().map(|path| (path, handle));
    state
}

fn close_chat(s: &mut ShellState) {
    if s.island.chat.take().is_some() {
        s.island.interactions = Interactions::default();
        commands::sync_thread_streams(s);
    }
}

pub(crate) fn disconnect(s: &mut ShellState) {
    s.island.online = false;
    s.island.next_billing = None;
    stop(s);
}

fn stop(s: &mut ShellState) {
    s.island.pipe = None;
    s.island.ready = false;
    s.island.docking = None;
    s.island.snapshot = Value::Null;
    close_chat(s);
}

fn entitled(s: &ShellState, billing: bool) -> bool {
    !billing || (s.account_state == "signed-in" && s.billing_access == "granted")
}

pub(super) fn reconcile(s: &mut ShellState, tx: &mut Tx) {
    if !s.island.supported() || !s.island.online || !s.threads_hydrated {
        return;
    }
    let now = Instant::now();
    if billing_enabled() {
        if s.account_state != "signed-in" {
            if s.island.next_billing.is_some() {
                s.billing_access.clear();
            }
            s.island.next_billing = None;
        } else if s.island.next_billing.is_none_or(|at| now >= at) {
            commands::send(ShellCommand::FetchBillingStatus);
            let interval = Duration::from_secs(600);
            s.island.next_billing = Some(now + interval);
            tx.wake_after(interval);
        }
    }
    if needs_alto(s) || s.settings_toggles.get("notch-island") == Some(&false) {
        if s.island.pipe.is_some() {
            stop(s);
        }
        return;
    }
    if s.island.pipe.is_none() && s.island.retry.is_none_or(|at| now >= at) {
        let Some((path, app)) = s.island.launch.clone() else {
            return;
        };
        s.island.generation += 1;
        s.island.pipe = Some(host::start(path, app, s.island.generation));
    }
    if !s.island.ready {
        return;
    }
    if s.island.dirty {
        let snapshot = projection::snapshot(s);
        if snapshot == s.island.snapshot || s.island.send(snapshot.clone()) {
            s.island.snapshot = snapshot;
            s.island.dirty = false;
        } else {
            tx.wake_after(Duration::from_millis(100));
        }
        if s.island.thread().is_some_and(|id| {
            !s.threads
                .iter()
                .any(|row| &row.id == id && row.deleted_at.is_empty())
        }) {
            stop(s);
            tx.wake_after(Duration::ZERO);
            return;
        }
    }
    if let Some(chat) = &s.island.chat {
        if chat.dirty && !chat.options.is_null() {
            if s.island.send(chat.render()) {
                if let Some(chat) = &mut s.island.chat {
                    chat.dirty = false;
                }
            } else {
                tx.wake_after(Duration::from_millis(100));
            }
        }
    }
}

pub(crate) fn update(s: &mut ShellState, id: &str, detail: &Value) {
    if s.island.thread().map(String::as_str) != Some(id) || detail["thread"]["id"] != id {
        return;
    }
    s.island.interactions.sync(&detail["thread"]);
    let card = if matches!(
        detail["thread"]["session"]["status"].as_str(),
        Some("closed" | "error")
    ) {
        s.island.interactions = Default::default();
        None
    } else {
        s.island.interactions.island_card()
    };
    let Some(row) = s.threads.iter().find(|row| row.id == id) else {
        return;
    };
    let mut chat = projection::Chat::from_detail(s, row, detail, card);
    if let Some(previous) = s.island.chat.take() {
        chat.restore_expansion(previous.expanded);
    }
    s.island.chat = Some(chat);
}

fn event(s: &mut ShellState, tx: &mut Tx, app: &AppHandle<ShellState>, message: Value) {
    if needs_alto(s) || s.settings_toggles.get("notch-island") == Some(&false) {
        return;
    }
    let kind = message["type"].as_str().unwrap_or_default();
    let id = message["threadId"].as_str().unwrap_or_default();
    match kind {
        "ready" => {
            s.island.ready = true;
            s.island.dirty = true;
            s.island.failures = 0;
            // Other English labels match AppSnap's defaults.
            s.island
                .send(json!({"type":"labels","loadingChat":"Loading chat…"}));
            s.island.send(projection::icons());
        }
        "island-open-app" => {
            app.show();
            app.focus();
        }
        "island-chat-close" => close_chat(s),
        "island-open-thread" | "island-chat-open"
            if s.threads
                .iter()
                .any(|t| t.id == id && t.deleted_at.is_empty()) =>
        {
            if kind == "island-open-thread" {
                commands::open_thread(s, id.into(), tx);
                app.show();
                app.focus();
            } else {
                s.island.interactions = Default::default();
                s.island.chat = Some(projection::Chat::new(id));
                // AppSnap can decline a dock while suppressed by a full-screen app.
                if s.island.docking.take().is_some_and(|(target, at)| {
                    target == id && at.elapsed() < Duration::from_secs(5)
                }) {
                    s.quick_chat.close_docked(id);
                }
                commands::sync_thread_streams(s);
                // A thread already visible in another window has no new initial chunk.
                commands::send(ShellCommand::LoadQuickChat(id.into()));
            }
        }
        _ if s.island.thread().map(String::as_str) != Some(id) => (),
        "island-chat-popout" => {
            crate::quick_chat::pop_out(s, id.into(), tx);
            close_chat(s);
        }
        "island-chat-approval" => {
            if let Some(command) = s.island.interactions.island_response(&message) {
                commands::send(ShellCommand::RespondInteraction(command));
            }
        }
        "island-chat-stop" => commands::send(ShellCommand::StopTurn(id.into())),
        "island-chat-send" => {
            let Some(chat) = &s.island.chat else { return };
            let Some(text) = message["text"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.encode_utf16().count() <= 20_000)
            else {
                return;
            };
            if !chat.options.is_null() {
                commands::send(ShellCommand::IslandReply(
                    id.into(),
                    text.into(),
                    chat.options.clone(),
                ));
            }
        }
        "island-chat-toggle" => {
            if let (Some(chat), Some(item), Some(open)) = (
                &mut s.island.chat,
                message["itemId"].as_str(),
                message["open"].as_bool(),
            ) {
                chat.toggle(item, open);
            }
        }
        _ => (),
    }
}
