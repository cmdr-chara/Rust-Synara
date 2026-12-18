//! Composer prompts come from the activity, but only the pending projection
//! can authorize a reply. A provider may reuse a request id after reconnect.
use crate::commands::{send, ShellCommand};
use crate::state::ShellState;
use crate::theme::Synara;
use crate::type_scale::type_;
use rune::{col, el, row, text, El, TextEdit};
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Request {
    thread: String,
    id: String,
    generation: Option<String>,
    approval: bool,
}

#[derive(Default)]
struct Answer {
    choices: Vec<String>,
    custom: TextEdit,
}

impl Answer {
    fn toggle(&mut self, label: &str, multi: bool) {
        if let Some(index) = self.choices.iter().position(|s| s == label) {
            self.choices.remove(index);
        } else {
            if !multi {
                self.choices.clear();
                self.custom = TextEdit::default();
            }
            self.choices.push(label.to_owned());
        }
    }

    fn value(&self, multi: bool) -> Option<Value> {
        let custom = self.custom.text.trim();
        if multi {
            let mut values = self.choices.clone();
            if !custom.is_empty() {
                values.push(custom.to_owned());
            }
            return (!values.is_empty()).then(|| json!(values));
        }
        if !custom.is_empty() {
            return Some(json!(custom));
        }
        self.choices.first().map(|choice| json!(choice))
    }
}

#[derive(Default)]
struct Draft {
    #[cfg(target_os = "macos")]
    approval_token: Option<String>,
    page: usize,
    answers: Vec<Answer>,
    sending: bool,
    attempt: Value,
}

#[derive(Default)]
pub(crate) struct Interactions {
    request: Option<Request>,
    payload: Value,
    drafts: HashMap<Request, Draft>,
}

fn questions(payload: &Value) -> &[Value] {
    payload["questions"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn pending(thread: &Value) -> Vec<(Request, &Value)> {
    let Some(tid) = thread["id"].as_str() else {
        return vec![];
    };
    let mut requests: Vec<_> = thread["pendingInteractions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| matches!(p["status"].as_str(), Some("pending" | "retryable")))
        .filter_map(|p| {
            let approval = match p["interactionKind"].as_str()? {
                "approval" => true,
                "userInput" => false,
                _ => return None,
            };
            Some((
                Request {
                    thread: tid.to_owned(),
                    id: p["requestId"].as_str()?.to_owned(),
                    generation: p["lifecycleGeneration"].as_str().map(str::to_owned),
                    approval,
                },
                p,
            ))
        })
        .collect();
    requests.sort_by_key(|(request, _)| !request.approval);
    requests
}

impl Interactions {
    pub(crate) fn sync(&mut self, thread: &Value) {
        let requests = pending(thread);
        self.drafts
            .retain(|key, _| thread["id"] != key.thread || requests.iter().any(|(r, _)| r == key));
        self.request = None;
        self.payload = Value::Null;
        for (request, row) in requests {
            let kind = if request.approval {
                "approval.requested"
            } else {
                "user-input.requested"
            };
            let Some(activity) = thread["activities"]
                .as_array()
                .into_iter()
                .flatten()
                .rev()
                .find(|a| {
                    let payload = &a["payload"];
                    a["kind"] == kind
                        && payload["requestId"] == request.id
                        && payload["lifecycleGeneration"].as_str() == request.generation.as_deref()
                        && (row["turnId"].is_null()
                            || a["turnId"].is_null()
                            || a["turnId"] == row["turnId"])
                })
            else {
                continue;
            };
            let payload = &activity["payload"];
            let prompts = questions(payload);
            if !request.approval
                && (prompts.is_empty()
                    || prompts
                        .iter()
                        .any(|q| q["id"].as_str().is_none() || q["question"].as_str().is_none()))
            {
                continue;
            }
            let draft = self.drafts.entry(request.clone()).or_default();
            draft.answers.resize_with(prompts.len(), Answer::default);
            draft.page = draft.page.min(prompts.len().saturating_sub(1));
            if draft.attempt != row["responseCommandId"] {
                #[cfg(target_os = "macos")]
                { draft.approval_token = None; }
                draft.sending = false;
                draft.attempt = row["responseCommandId"].clone();
            }
            self.request = Some(request);
            self.payload = payload.clone();
            break;
        }
    }

    pub(crate) fn visible(&self, s: &ShellState) -> bool {
        self.request.as_ref().is_some_and(|r| {
            s.selected_thread.as_ref() == Some(&r.thread)
                && (!crate::design_canvas::chrome::active(s)
                    || s.canvas.chat_id == s.selected_thread)
        })
    }

    pub(crate) fn failed(&mut self, command: &Value) {
        for (key, draft) in &mut self.drafts {
            if command["threadId"] == key.thread
                && command["requestId"] == key.id
                && command["lifecycleGeneration"].as_str() == key.generation.as_deref()
                && key.approval == (command["type"] == "thread.approval.respond")
            {
                draft.sending = false;
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn island_card(&mut self) -> Option<Value> {
        let key = self.request.as_ref().filter(|key| key.approval)?;
        let draft = self.drafts.get_mut(key)?;
        if draft.sending {
            return None;
        }
        let token = draft.approval_token.get_or_insert_with(|| uuid::Uuid::new_v4().to_string());
        let summary = self.payload["toolName"].as_str().unwrap_or("Pending approval");
        let detail = ["detail", "toolParamsDisplay", "permissionProfile"].iter()
            .filter_map(|key| self.payload.get(*key).filter(|v| !v.is_null()))
            .map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))
            .collect::<Vec<_>>().join("\n");
        Some(json!({"requestId": token, "summary": crate::island::label(summary, 200),
            "detail": crate::island::chat_text(&detail, 1200)}))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn island_response(&mut self, event: &Value) -> Option<Value> {
        let key = self.request.as_ref()?;
        let token = self.drafts.get(key)?.approval_token.as_ref()?;
        let action = event["decision"].as_str()?;
        if !key.approval || event["threadId"] != key.thread || event["requestId"] != *token
            || !matches!(action, "accept" | "decline")
        {
            return None;
        }
        self.response(action)
    }

    fn response(&mut self, action: &str) -> Option<Value> {
        let key = self.request.as_ref()?;
        let draft = self.drafts.get_mut(key)?;
        if draft.sending {
            return None;
        }
        let mut cmd = json!({"threadId":key.thread,"requestId":key.id});
        if let Some(generation) = &key.generation {
            cmd["lifecycleGeneration"] = json!(generation);
        }
        if key.approval {
            if !matches!(action, "decline" | "accept" | "acceptForSession" | "cancel") {
                return None;
            }
            cmd["type"] = json!("thread.approval.respond");
            cmd["decision"] = json!(action);
        } else {
            let prompts = questions(&self.payload);
            let mut answers = serde_json::Map::new();
            if action == "advance" {
                for (i, q) in prompts.iter().enumerate().take(draft.page + 1) {
                    let value = draft.answers[i].value(q["multiSelect"] == true)?;
                    answers.insert(q["id"].as_str()?.to_owned(), value);
                }
                if draft.page + 1 < prompts.len() {
                    draft.page += 1;
                    return None;
                }
            } else if action != "cancel" {
                return None;
            }
            cmd["type"] = json!("thread.user-input.respond");
            cmd["answers"] = Value::Object(answers);
        }
        draft.sending = true;
        Some(cmd)
    }
}

const HEIGHT: f32 = 234.;
pub(crate) fn extra_height(s: &ShellState) -> f32 {
    if s.interactions.visible(s) {
        HEIGHT - 94.
    } else {
        0.
    }
}

type PanelState = fn(&mut ShellState) -> (bool, &mut Interactions);

fn action(key: &Request, id: &'static str, label: &'static str, t: &Synara, get: PanelState) -> El {
    let request = key.clone();
    crate::motion::interactive_button(
        el().key(format!("question-{id}"))
            .role("button")
            .label(label)
            .focusable(true)
            .press_on_return()
            .radius(7.)
            .px(9.)
            .h(28.)
            .center()
            .fill(t.chip_fill)
            .child(text(label).font(type_::label_medium()).color(t.foreground)),
        t.button_secondary_hover,
    )
    .on_press(move |s: &mut ShellState| {
        let (visible, state) = get(s);
        if !visible || state.request.as_ref() != Some(&request) {
            return;
        }
        if id == "back" {
            if let Some(draft) = state.drafts.get_mut(&request) {
                draft.page = draft.page.saturating_sub(1);
            }
        } else if let Some(command) = state.response(id) {
            send(ShellCommand::RespondInteraction(command));
        }
    })
}

pub(crate) fn panel(s: &ShellState, t: &Synara) -> Option<El> {
    let state = &s.interactions;
    if !state.visible(s) {
        return None;
    }
    panel_for(state, t, |s| {
        (s.interactions.visible(s), &mut s.interactions)
    })
}

pub(crate) fn panel_for(state: &Interactions, t: &Synara, get: PanelState) -> Option<El> {
    let key = state.request.as_ref()?;
    let button = |id, label| action(key, id, label, t, get);
    let draft = state.drafts.get(key)?;
    let payload = &state.payload;
    let mut body = col()
        .key("pending-body")
        .w_full()
        .grow(1.)
        .min_h(0.)
        .gap(5.)
        .scroll(rune::ScrollSpec::default());
    let mut buttons = row().w_full().gap(5.).items_center();
    let mut panel = col()
        .key("pending-panel")
        .w_full()
        .h(HEIGHT)
        .px(10.)
        .py(10.)
        .gap(6.)
        .radius(12.)
        .fill(t.card)
        .border(1., t.border)
        .disabled(draft.sending);
    if key.approval {
        let title = payload["requestKind"].as_str().unwrap_or("tool");
        body = body.child(
            text(format!("Approval required · {title}"))
                .font(type_::label_medium())
                .color(t.foreground),
        );
        for field in [
            "toolName",
            "detail",
            "toolParamsDisplay",
            "permissionProfile",
        ] {
            let value = &payload[field];
            if value.is_null() || field == "detail" && value == &payload["toolName"] {
                continue;
            }
            let description = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            body = body.child(
                text(description)
                    .font(type_::body())
                    .w_full()
                    .wrap()
                    .color(t.foreground),
            );
        }
        if payload["sessionApprovalAvailable"] != false && payload["approvalScope"].is_null() {
            body = body.child(button("acceptForSession", "Allow for session"));
        }
        buttons = buttons
            .child(button("cancel", "Cancel turn"))
            .child(button("decline", "Decline"))
            .child(button("accept", "Allow once"));
    } else {
        let prompts = questions(payload);
        let index = draft.page;
        let q = &prompts[index];
        let multi = q["multiSelect"] == true;
        let answer = &draft.answers[index];
        let header = q["header"].as_str().unwrap_or("Question");
        let prompt = q["question"].as_str()?;
        body = body
            .child(
                text(format!("{header} · {} / {}", index + 1, prompts.len()))
                    .font(type_::ui_sm())
                    .color(t.muted_foreground),
            )
            .child(
                text(prompt.to_owned())
                    .w_full()
                    .wrap()
                    .font(type_::label_medium())
                    .color(t.foreground),
            );
        for (i, option) in q["options"].as_array().into_iter().flatten().enumerate() {
            let Some(label) = option["label"].as_str() else {
                continue;
            };
            let selected = answer.choices.iter().any(|s| s == label)
                && (multi || answer.custom.text.trim().is_empty());
            let choice = label.to_owned();
            let request = key.clone();
            let mut line = col()
                .key(format!("question-{index}-option-{i}"))
                .role("button")
                .label(label.to_owned())
                .focusable(true)
                .press_on_return()
                .w_full()
                .px(8.)
                .py(5.)
                .radius(6.)
                .fill(if selected {
                    t.accent_blue.alpha(0.14)
                } else {
                    t.chip_fill
                })
                .child(
                    text(choice.clone())
                        .w_full()
                        .wrap()
                        .font(type_::body())
                        .color(if selected {
                            t.accent_blue
                        } else {
                            t.foreground
                        }),
                );
            if let Some(description) = option["description"].as_str().filter(|s| *s != label) {
                line = line.child(
                    text(description.to_owned())
                        .w_full()
                        .wrap()
                        .font(type_::ui_sm())
                        .color(t.muted_foreground),
                );
            }
            body = body.child(
                crate::motion::interactive_row(line.into(), t.button_secondary_hover).on_press(
                    move |s: &mut ShellState| {
                        if let Some(draft) = get(s).1.drafts.get_mut(&request) {
                            if !draft.sending && draft.page == index {
                                draft.answers[index].toggle(&choice, multi);
                            }
                        }
                    },
                ),
            );
        }
        let request = key.clone();
        panel = panel.child(body).child(
            rune::text_input(&answer.custom, type_::body())
                .key(format!("question-input-{index}"))
                .label("Your answer")
                .w_full()
                .h(30.)
                .px(8.)
                .placeholder("Your answer", t.muted_foreground)
                .fill(t.chip_fill)
                .color(t.foreground)
                .on_edit(move |s: &mut ShellState| {
                    &mut get(s).1.drafts.get_mut(&request).unwrap().answers[index].custom
                }),
        );
        buttons = buttons.child(button("cancel", "Cancel"));
        if index > 0 {
            buttons = buttons.child(button("back", "Back"));
        }
        let label = if index + 1 == prompts.len() {
            "Submit"
        } else {
            "Next"
        };
        return Some(
            panel
                .child(
                    buttons.child(button("advance", label).disabled(answer.value(multi).is_none())),
                )
                .into(),
        );
    }
    Some(panel.child(body).child(buttons).into())
}
