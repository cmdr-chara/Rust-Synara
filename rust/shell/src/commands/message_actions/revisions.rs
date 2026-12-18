use super::{now_iso, send, uuid, ShellCommand};
use crate::commands::composer_selection;
use crate::{col, el, row, text, type_, El, Kit, ShellState};
use serde_json::{json, Value};
use std::collections::HashMap;

fn editable<'a>(messages: &'a [Value], latest: &Value, active: bool) -> Option<&'a str> {
    let index = messages.iter().rposition(|m| {
        m["role"] == "user"
            && matches!(
                m["source"].as_str(),
                None | Some("native" | "async-user-input")
            )
    })?;
    let message = &messages[index];
    let id = message["id"].as_str()?;
    if message["source"] == "async-user-input"
        || messages
            .iter()
            .any(|m| m["asyncUserInput"]["response"]["messageId"] == id)
    {
        return None;
    }
    let mut turns = messages[index..]
        .iter()
        .filter_map(|m| m["turnId"].as_str().filter(|s| !s.is_empty()));
    if let Some(first) = turns.next() {
        return turns.all(|turn| turn == first).then_some(id);
    }
    let failed = matches!(latest["state"].as_str(), Some("error" | "interrupted"))
        && latest["assistantMessageId"].is_null()
        && latest["pendingMessageId"] == id;
    (active || failed).then_some(id)
}

fn revert_targets<'a>(
    messages: &'a [Value],
    counts: &std::collections::HashMap<&str, u64>,
) -> Vec<(&'a str, u64)> {
    let mut result = Vec::new();
    let mut user = None;
    for message in messages {
        let id = message["id"].as_str();
        if message["role"] == "user" {
            user = id;
        } else if let Some(count) = id.and_then(|key| counts.get(key)) {
            if let Some(source) = user.take() {
                result.push((source, count.saturating_sub(1)));
            }
        }
    }
    result
}

#[derive(Default)]
pub(crate) struct Revisions {
    thread: String,
    tail: Option<String>,
    targets: HashMap<String, u64>,
    editing: Option<String>,
    draft: rune::TextEdit,
    confirm: Option<(String, u64)>,
    pending: Option<String>,
    reverting: bool,
}

impl Revisions {
    pub(crate) fn sync(&mut self, thread: &Value) {
        let id = thread["id"].as_str().unwrap_or_default();
        if self.thread != id {
            *self = Self {
                thread: id.into(),
                ..Default::default()
            };
        }
        let messages = thread["messages"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        self.tail = editable(
            messages,
            &thread["latestTurn"],
            thread["session"]["activeTurnId"].is_string(),
        )
        .map(str::to_owned);
        if self.editing != self.tail {
            self.editing = None;
        }
        let mut counts = HashMap::new();
        let mut by_turn = HashMap::new();
        for checkpoint in thread["checkpoints"].as_array().into_iter().flatten() {
            let Some(count) = checkpoint["checkpointTurnCount"].as_u64() else {
                continue;
            };
            if let Some(id) = checkpoint["assistantMessageId"].as_str() {
                counts.insert(id, count);
            }
            if let Some(turn) = checkpoint["turnId"].as_str() {
                by_turn.insert(turn, count);
            }
        }
        for message in messages.iter().filter(|m| m["role"] == "assistant") {
            if let (Some(id), Some(count)) = (
                message["id"].as_str(),
                message["turnId"].as_str().and_then(|t| by_turn.get(t)),
            ) {
                counts.entry(id).or_insert(*count);
            }
        }
        self.targets = revert_targets(messages, &counts)
            .into_iter()
            .map(|(id, count)| (id.to_owned(), count))
            .collect();
        if self
            .confirm
            .as_ref()
            .is_some_and(|(id, count)| self.targets.get(id) != Some(count))
        {
            self.confirm = None;
        }
        self.reverting = thread["activities"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|a| a["kind"].as_str())
            .find(|k| k.starts_with("checkpoint.revert."))
            == Some("checkpoint.revert.started");
    }

    pub(crate) fn finish(&mut self, command: &str, success: bool) {
        if self.pending.as_deref() == Some(command) {
            self.pending = None;
            if success {
                self.editing = None;
            }
        }
    }

    pub(crate) fn editing(&self) -> bool {
        self.editing.is_some()
    }
    pub(crate) fn confirming(&self) -> bool {
        self.confirm.is_some()
    }
    pub(crate) fn cancel(&mut self) {
        self.confirm = None;
        if self.pending.is_none() {
            self.editing = None;
        }
    }
}

fn busy(s: &ShellState) -> bool {
    s.working
        || crate::commands::shared_client().is_none()
        || s.revisions.pending.is_some()
        || s.revisions.reverting
        || s.selected_thread.as_ref() != Some(&s.revisions.thread)
        || s.messages
            .iter()
            .any(|m| matches!(m.id, crate::state::MessageId::Pending(_)))
}

fn dispatch(s: &mut ShellState, mut command: Value) {
    let id = uuid();
    command["threadId"] = json!(s.revisions.thread);
    command["createdAt"] = json!(now_iso());
    command["commandId"] = json!(id);
    s.revisions.pending = Some(id);
    send(ShellCommand::MessageAction(command));
}

pub(crate) fn confirm_revert(s: &mut ShellState) {
    let Some((id, count)) = s.revisions.confirm.take() else {
        return;
    };
    if busy(s) || s.revisions.targets.get(&id) != Some(&count) {
        return;
    }
    dispatch(
        s,
        json!({"type":"thread.checkpoint.revert","scope":"thread","turnCount":count,"messageId":id}),
    );
}

pub(crate) fn confirmation(s: &ShellState, k: &Kit, w: f32, h: f32) -> Option<El> {
    let (_, count) = s.revisions.confirm.as_ref()?;
    Some(crate::project_menu::confirmation_overlay(s,k,w,h,format!("Revert this thread to checkpoint {count}?"),
        "This will restore workspace files and discard newer messages and turn diffs in this thread. This action cannot be undone.".into(),
        |s|s.revisions.cancel(),confirm_revert))
}

fn submit(s: &mut ShellState) {
    let Some(id) = s.revisions.editing.clone() else {
        return;
    };
    let draft = s.revisions.draft.text.trim().to_owned();
    if busy(s) || draft.is_empty() || s.revisions.tail.as_ref() != Some(&id) {
        return;
    }
    let thread = s.revisions.thread.clone();
    let selection = composer_selection(s, Some(&thread));
    dispatch(
        s,
        json!({"type":"thread.message.edit-and-resend","messageId":id,"text":draft,
        "modelSelection":selection,"runtimeMode":s.runtime_mode,"interactionMode":s.interaction_mode}),
    );
}

pub(crate) fn editor(s: &ShellState, i: usize, k: &Kit) -> Option<El> {
    let id = s.messages[i].id.saved()?;
    if s.revisions.editing.as_deref() != Some(id) {
        return None;
    }
    let pending = s.revisions.pending.is_some();
    Some(
        col()
            .key("message-editor")
            .w_full()
            .max_w(448.)
            .gap(8.)
            .child(
                rune::text_input(&s.revisions.draft, type_::body())
                    .key("message-edit-text")
                    .label("Edit message")
                    .w_full()
                    .h(96.)
                    .color(k.c.text_base)
                    .disabled(pending)
                    .on_edit(|s: &mut ShellState| &mut s.revisions.draft)
                    .on_submit(|s: &mut ShellState, _| submit(s)),
            )
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(8.)
                    .child(el().grow(1.))
                    .child(
                        el().key("edit-cancel")
                            .label("Cancel")
                            .role("button")
                            .px(10.)
                            .py(5.)
                            .disabled(pending)
                            .child(text("Cancel").font(type_::body()).color(k.c.text_base))
                            .on_press(|s: &mut ShellState| s.revisions.cancel()),
                    )
                    .child(
                        el().key("edit-submit")
                            .label("Save and resend")
                            .role("button")
                            .px(10.)
                            .py(5.)
                            .radius(7.)
                            .fill(k.c.text_accent)
                            .disabled(busy(s) || s.revisions.draft.text.trim().is_empty())
                            .child(
                                text("Save and resend")
                                    .font(type_::body())
                                    .color(crate::theme::c("#ffffff")),
                            )
                            .on_press(submit),
                    ),
            ),
    )
}

pub(crate) fn buttons(mut actions: El, s: &ShellState, i: usize, k: &Kit) -> El {
    let Some(id) = s.messages[i].id.saved() else {
        return actions;
    };
    if s.revisions.tail.as_deref() == Some(id) {
        let id = id.to_owned();
        actions = actions.child(
            el().key(format!("uedit-{i}"))
                .role("button")
                .label("Edit message")
                .size(16., 16.)
                .center()
                .disabled(busy(s))
                .child(rune::icon(&crate::central_icons::CI_PENCIL, 11.).color(k.c.text_faint))
                .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                    if busy(s) || s.revisions.tail.as_ref() != Some(&id) {
                        return;
                    }
                    if let Some(m) = s.messages.iter().find(|m| m.id.saved() == Some(&id)) {
                        s.revisions.draft = rune::TextEdit::new(&m.body);
                        s.revisions.editing = Some(id.clone());
                        tx.focus("message-edit-text", true);
                    }
                }),
        );
    }
    if let Some(&count) = s.revisions.targets.get(id) {
        let id = id.to_owned();
        actions = actions.child(
            el().key(format!("urevert-{i}"))
                .role("button")
                .label("Revert to message")
                .size(16., 16.)
                .center()
                .disabled(busy(s))
                .child(rune::icon(&crate::central_icons::CI_UNDO, 11.).color(k.c.text_faint))
                .on_press(move |s: &mut ShellState| {
                    if !busy(s) && s.revisions.targets.get(&id) == Some(&count) {
                        s.revisions.confirm = Some((id.clone(), count));
                    }
                }),
        );
    }
    actions
}
