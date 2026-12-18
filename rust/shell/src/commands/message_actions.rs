use super::{
    now_iso, open_thread, push_error_toast, refresh_shell_snapshot, send, uuid, Client,
    ShellCommand,
};
use crate::{col, el, row, text, type_, El, Kit, ShellState};
use rune::AppHandle;
use serde_json::{json, Value};
use std::sync::Arc;
pub(crate) mod revisions;

pub(super) fn dispatch(client: &Arc<Client>, handle: &AppHandle<ShellState>, command: Value) {
    let target = command["threadId"].as_str().unwrap_or_default().to_owned();
    let fork = command["sourceThreadId"].as_str().map(str::to_owned);
    let id = command["commandId"].as_str().unwrap_or_default().to_owned();
    let result = client.call_result("orchestration.dispatchCommand", command);
    let success = matches!(result, Ok(Some(_)));
    handle.update(move |s, _| s.revisions.finish(&id, success));
    if !matches!(result, Ok(Some(_))) {
        let error = result
            .err()
            .unwrap_or_else(|| "Missing server confirmation.".into());
        handle.update(move |s, _| push_error_toast(s, "Message action failed", &error));
        return;
    }
    if let Some(source) = fork {
        refresh_shell_snapshot(client, handle);
        handle.update(move |s, tx| {
            if s.surface == "chat" && s.selected_thread.as_ref() == Some(&source) {
                open_thread(s, target, tx);
            }
        });
    } else if let Some(detail) = client.call(
        "orchestration.getThreadDetailSnapshot",
        json!({"threadId":target}),
    ) {
        handle.update(move |s, _| {
            if s.selected_thread.as_ref() == Some(&target) {
                crate::state::apply_thread_detail(s, &detail);
            }
        });
    }
}

fn fork(s: &ShellState, source: &str, message: &str) {
    let Some(t) = s.threads.iter().find(|t| t.id == source) else {
        return;
    };
    let worktree = t.env_mode == "worktree" && !t.worktree_path.is_empty();
    let branch = (!t.branch.is_empty()).then_some(&t.branch);
    let path = worktree.then_some(&t.worktree_path);
    let associated_path = (!t.associated_worktree_path.is_empty())
        .then_some(&t.associated_worktree_path)
        .or(path);
    let associated_branch = (!t.associated_worktree_branch.is_empty())
        .then_some(&t.associated_worktree_branch)
        .or(branch);
    let associated_ref = (!t.associated_worktree_ref.is_empty())
        .then_some(&t.associated_worktree_ref)
        .or(associated_branch);
    send(ShellCommand::MessageAction(json!({
        "type": "thread.fork.create", "commandId":uuid(), "threadId":uuid(),
        "sourceThreadId":source, "throughMessageId":message, "projectId":t.project_id,
        "title":t.title, "modelSelection":t.model_selection,
        "runtimeMode":s.runtime_mode, "interactionMode":s.interaction_mode,
        "envMode":if worktree { "worktree" } else { "local" },
        "branch":branch, "worktreePath":path,
        "workingDirectory":(!t.working_directory.is_empty()).then_some(&t.working_directory),
        "associatedWorktreePath":associated_path.filter(|_|worktree),
        "associatedWorktreeBranch":associated_branch.filter(|_|worktree),
        "associatedWorktreeRef":associated_ref.filter(|_|worktree),
        "importedMessages":"source-through-message", "createdAt":now_iso(),
    })));
}

fn change_pin(thread: &str, message: &str, action: &str, done: Option<bool>) {
    let mut command = json!({
        "type":format!("thread.pinned-message.{action}"), "commandId":uuid(),
        "threadId":thread, "messageId":message, "createdAt":now_iso(),
    });
    if let Some(done) = done {
        command["done"] = json!(done);
    }
    send(ShellCommand::MessageAction(command));
}

pub(crate) fn buttons(mut actions: El, s: &ShellState, i: usize, k: &Kit) -> El {
    let Some(saved) = s.messages[i].id.saved() else {
        return actions;
    };
    let Some(t) = s
        .threads
        .iter()
        .find(|t| Some(&t.id) == s.selected_thread.as_ref())
    else {
        return actions;
    };
    if s.messages[i].role == "assistant"
        && t.parent_thread_id.is_empty()
        && t.sidechat_source_thread_id.is_empty()
    {
        let source = t.id.clone();
        let message = saved.to_owned();
        actions = actions.child(
            el().key(format!("fork-{i}"))
                .role("button")
                .label("Fork from message")
                .size(16., 16.)
                .center()
                .child(rune::icon(&crate::central_icons::CI_FORK, 12.).color(k.c.text_muted))
                .on_press(move |s: &mut ShellState| fork(s, &source, &message)),
        );
    }
    let source = t.id.clone();
    let message = saved.to_owned();
    let pinned = s
        .message_pins
        .entries
        .iter()
        .any(|pin| pin["messageId"] == message);
    actions.child(
        el().key(format!("pin-msg-{i}"))
            .role("button")
            .label(if pinned {
                "Unpin message"
            } else {
                "Pin message"
            })
            .size(16., 16.)
            .center()
            .child(
                rune::icon(
                    if pinned {
                        &crate::central_icons::CI_PIN_FILLED
                    } else {
                        &crate::central_icons::CI_PIN
                    },
                    12.,
                )
                .color(if pinned {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }),
            )
            .on_press(move |_: &mut ShellState| {
                change_pin(
                    &source,
                    &message,
                    if pinned { "remove" } else { "add" },
                    None,
                )
            }),
    )
}

const LABEL_LIMIT: usize = 60;

fn truncate_label(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (i, c) in text.char_indices() {
        units += c.len_utf16();
        if units > limit {
            return &text[..i];
        }
    }
    text
}

fn derive_label(body: &str) -> String {
    use std::sync::LazyLock;
    // ECMAScript whitespace includes the BOM and excludes NEXT LINE.
    static MARKER: LazyLock<regex::Regex> = LazyLock::new(|| {
        let pattern = r"^\s*(?:#{1,6}\s+|>+\s*|[-*+]\s+|[0-9]+[.)]\s+)";
        regex::Regex::new(&pattern.replace(r"\s", r"[\s\uFEFF--\u0085]")).unwrap()
    });
    let whitespace = |c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
    let line = body
        .lines()
        .map(|line| MARKER.replace(line, ""))
        .find(|line| !line.trim_matches(whitespace).is_empty())
        .unwrap_or_default();
    let plain = line.replace(['*', '_', '`', '~'], "");
    let label = plain
        .split(whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if label.encode_utf16().count() > LABEL_LIMIT {
        format!("{}…", truncate_label(&label, LABEL_LIMIT - 1))
    } else {
        label
    }
}

#[derive(Default)]
pub(crate) struct Pins {
    thread: String,
    entries: Vec<Value>,
    edit: Option<String>,
    input: rune::TextEdit,
    jump: Option<(String, std::time::Instant)>,
}

impl Pins {
    pub(crate) fn sync(&mut self, thread: &Value) {
        let id = thread["id"].as_str().unwrap_or_default();
        if self.thread != id {
            *self = Self::default();
            self.thread = id.to_owned();
        }
        self.entries = thread["pinnedMessages"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if self
            .edit
            .as_ref()
            .is_some_and(|id| !self.entries.iter().any(|p| p["messageId"] == *id))
        {
            self.cancel_edit();
        }
    }

    pub(crate) fn editing(&self) -> bool {
        self.edit.is_some()
    }

    pub(crate) fn cancel_edit(&mut self) {
        self.edit = None;
        self.input = Default::default();
    }

    fn start_edit(&mut self, id: &str, label: &str, tx: &mut rune::Tx) {
        self.jump = None;
        self.edit = Some(id.to_owned());
        self.input = rune::TextEdit::new(label);
        tx.focus("pin-label", true);
    }

    fn commit(&mut self) {
        let Some(id) = self.edit.take() else { return };
        let label = truncate_label(self.input.text.trim(), LABEL_LIMIT);
        send(ShellCommand::MessageAction(json!({
            "type":"thread.pinned-message.label.set","commandId":uuid(),
            "threadId":self.thread,"messageId":id,"createdAt":now_iso(),
            "label":(!label.is_empty()).then_some(label)
        })));
        self.input = Default::default();
    }
}

pub(crate) fn poll_jump(s: &mut ShellState, tx: &mut rune::Tx) -> bool {
    let pins = &mut s.message_pins;
    if !s.env_panel_open || s.selected_thread.as_ref() != Some(&pins.thread) {
        pins.jump = None;
        if pins.editing() {
            pins.cancel_edit();
        }
        return false;
    }
    let Some((id, deadline)) = &pins.jump else {
        return false;
    };
    if let Some(delay) = deadline.checked_duration_since(std::time::Instant::now()) {
        tx.wake_after(delay);
        return false;
    }
    let target = s.messages.iter().position(|m| m.id.saved() == Some(id));
    pins.jump = None;
    let Some(i) = target else { return false };
    s.env_panel_open = false;
    crate::thread_find::reveal(s, i, tx);
    true
}

fn label_control(pins: &Pins, id: &str, label: String, available: bool, k: &Kit) -> El {
    if pins.edit.as_deref() == Some(id) {
        return rune::text_input(&pins.input, type_::body())
            .key("pin-label")
            .label("Pinned message label")
            .grow(1.)
            .min_w(0.)
            .single_line()
            .input_budget(rune::InputBudget::utf16_user(LABEL_LIMIT))
            .color(k.c.text_base)
            .on_edit(|s: &mut ShellState| &mut s.message_pins.input)
            .on_submit(|s: &mut ShellState, _| s.message_pins.commit())
            .on_focus_change(|s: &mut ShellState, focused, _| {
                if !focused {
                    s.message_pins.commit();
                }
            });
    }
    let display = if label.is_empty() {
        "Message unavailable".to_owned()
    } else {
        label.clone()
    };
    let message = id.to_owned();
    let edit = move |s: &mut ShellState, tx: &mut rune::Tx| {
        s.message_pins.start_edit(&message, &label, tx);
    };
    let jump = id.to_owned();
    let double = edit.clone();
    let keyboard = edit.clone();
    el().key(format!("env-pin-jump-{id}"))
        .role("button")
        .label(if available {
            format!("Jump to {display}")
        } else {
            "Rename unavailable message".into()
        })
        .focusable(true)
        .grow(1.)
        .min_w(0.)
        .hover_fill(k.c.layer_02)
        .child(
            text(display)
                .truncate()
                .font(type_::body())
                .color(k.c.text_base),
        )
        .on_press_tx(move |s: &mut ShellState, tx| {
            if !available {
                return edit(s, tx);
            }
            // Allow a second press to edit the label before closing the panel.
            let delay = std::time::Duration::from_millis(180);
            s.message_pins.jump = Some((jump.clone(), std::time::Instant::now() + delay));
            tx.wake_after(delay);
        })
        .on_double_press_tx(double)
        .on_key(move |s: &mut ShellState, ev, tx| {
            if !matches!(ev.key, rune::Key::Function(2) | rune::Key::Enter) {
                return false;
            }
            keyboard(s, tx);
            true
        })
}

pub(crate) fn panel(s: &ShellState, k: &Kit) -> Option<El> {
    let pins = &s.message_pins;
    if pins.entries.is_empty() || s.selected_thread.as_ref() != Some(&pins.thread) {
        return None;
    }
    let messages: std::collections::HashMap<_, _> = s
        .messages
        .iter()
        .filter_map(|m| Some((m.id.saved()?, m.body.as_str())))
        .collect();
    let mut list = col()
        .key("env-pins")
        .max_h(180.)
        .scroll(rune::ScrollSpec::default());
    for pin in &pins.entries {
        let Some(id) = pin["messageId"].as_str() else {
            continue;
        };
        let body = messages.get(id);
        let done = pin["done"] == true;
        let label = pin["label"]
            .as_str()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| body.map_or_else(String::new, |b| derive_label(b)));
        let thread = pins.thread.clone();
        let message = id.to_owned();
        let edit_id = message.clone();
        let remove_id = message.clone();
        let remove_thread = thread.clone();
        let edit_label = label.clone();
        list = list.child(
            row()
                .key(format!("env-pin-{id}"))
                .w_full()
                .h(30.)
                .items_center()
                .gap(6.)
                .child(
                    el().key(format!("env-pin-done-{id}"))
                        .role("button")
                        .label(if done {
                            "Mark as incomplete"
                        } else {
                            "Mark as done"
                        })
                        .size(20., 20.)
                        .center()
                        .child(
                            text(if done { "✓" } else { "○" })
                                .font(type_::body())
                                .color(k.c.text_muted),
                        )
                        .on_press(move |_: &mut ShellState| {
                            change_pin(&thread, &message, "done.set", Some(!done))
                        }),
                )
                .child(label_control(pins, id, label, body.is_some(), k))
                .child(
                    el().key(format!("env-pin-rename-{id}"))
                        .role("button")
                        .label("Rename pinned message")
                        .size(20., 20.)
                        .center()
                        .hover_fill(k.c.layer_02)
                        .child(
                            rune::icon(&crate::central_icons::CI_PENCIL, 12.).color(k.c.text_muted),
                        )
                        .on_press_tx(move |s: &mut ShellState, tx| {
                            s.message_pins.start_edit(&edit_id, &edit_label, tx)
                        }),
                )
                .child(
                    el().key(format!("env-pin-remove-{id}"))
                        .role("button")
                        .label("Remove pinned message")
                        .size(20., 20.)
                        .center()
                        .hover_fill(k.c.layer_02)
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CLOSE, 10.)
                                .color(k.c.text_muted),
                        )
                        .on_press(move |_: &mut ShellState| {
                            change_pin(&remove_thread, &remove_id, "remove", None)
                        }),
                ),
        );
    }
    Some(list)
}
