//! Projected plans can originate in any provider. Use the same ordering as
//! the server's latest_proposed_plan_is_actionable.
use crate::commands::{send, ShellCommand};
use crate::{col, el, row, text, type_, El, Kit, ShellState};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Plan {
    pub thread: String,
    pub id: String,
    pub markdown: String,
}

#[derive(Default)]
pub(crate) struct Plans {
    current: Option<Plan>,
    expanded: bool,
    pub sending: Option<Plan>,
}

impl Plan {
    fn latest(thread: &Value) -> Option<Self> {
        let turn = thread["latestTurn"]["turnId"].as_str();
        let plan = thread["proposedPlans"]
            .as_array()?
            .iter()
            .max_by_key(|plan| {
                (
                    turn.is_some() && plan["turnId"].as_str() == turn,
                    plan["updatedAt"].as_str(),
                    plan["id"].as_str(),
                )
            })?;
        let markdown = plan["planMarkdown"].as_str()?.trim();
        if !plan["implementedAt"].is_null() || markdown.is_empty() {
            return None;
        }
        Some(Self {
            thread: thread["id"].as_str()?.to_owned(),
            id: plan["id"].as_str()?.to_owned(),
            markdown: markdown.to_owned(),
        })
    }

    pub fn prompt(&self) -> String {
        format!("PLEASE IMPLEMENT THIS PLAN:\n{}", self.markdown)
    }

    pub fn source(&self) -> Value {
        json!({"threadId":self.thread, "planId":self.id})
    }
}

impl Plans {
    pub fn sync(&mut self, thread: &Value) {
        let next = Plan::latest(thread);
        if next != self.current {
            self.expanded = false;
            self.current = next;
        }
    }

    fn active(&self, s: &ShellState) -> Option<&Plan> {
        self.current.as_ref().filter(|plan| {
            s.selected_thread.as_ref() == Some(&plan.thread)
                && !s.working
                && !s.interactions.visible(s)
                && (!crate::design_canvas::chrome::chat_active(s)
                    || s.canvas.chat_id.as_ref() == Some(&plan.thread))
        })
    }

    pub fn assistant_body<'a>(&self, s: &ShellState, body: &'a str) -> std::borrow::Cow<'a, str> {
        if let Some(plan) = self.active(s) {
            if let Some((before, tail)) = body.split_once("<proposed_plan>") {
                if let Some((inner, after)) = tail.split_once("</proposed_plan>") {
                    if inner.trim() == plan.markdown {
                        return format!("{before}{after}").trim().to_owned().into();
                    }
                }
            }
        }
        body.into()
    }

    pub fn card(&self, s: &ShellState, k: &Kit) -> Option<El> {
        let plan = self.active(s)?;
        let mut body = plan.markdown.as_str();
        let title = heading(body.lines().next()?);
        if title.is_some() {
            body = body
                .split_once('\n')
                .map_or("", |(_, rest)| rest.trim_start());
        }
        if body
            .lines()
            .next()
            .and_then(heading)
            .is_some_and(|h| h.eq_ignore_ascii_case("summary"))
        {
            body = body
                .split_once('\n')
                .map_or("", |(_, rest)| rest.trim_start());
        }
        let cut = body
            .lines()
            .enumerate()
            .filter(|(_, l)| !l.trim().is_empty())
            .nth(8)
            .map(|(i, _)| i);
        let shown = match cut {
            Some(n) if !self.expanded => {
                body.lines().take(n).collect::<Vec<_>>().join("\n") + "\n\n..."
            }
            _ => body.to_owned(),
        };
        let button = |label: &'static str| {
            crate::motion::interactive_button(
                el().key(format!("plan-{label}"))
                    .role("button")
                    .label(label)
                    .focusable(true)
                    .press_on_return()
                    .h(28.)
                    .px(8.)
                    .center()
                    .radius(6.)
                    .fill(k.c.layer_02)
                    .child(text(label).font(type_::ui_sm()).color(k.c.text_base)),
                k.c.layer_01,
            )
        };
        let copy = plan.markdown.clone();
        let mut card = col()
            .key("proposed-plan")
            .w_full()
            .min_w(0.)
            .gap(8.)
            .px(12.)
            .py(12.)
            .radius(12.)
            .border(1., k.c.border_base)
            .fill(k.c.layer_01)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(6.)
                    .child(
                        text(title.unwrap_or("Proposed plan").to_owned())
                            .min_w(0.)
                            .grow(1.)
                            .wrap()
                            .font(type_::label_medium())
                            .color(k.c.text_base),
                    )
                    .child(button("Copy plan").on_press(move |_: &mut ShellState| {
                        send(ShellCommand::CopyText(copy.clone()));
                    })),
            );
        if !shown.is_empty() {
            card = card.child(crate::visuals::render_assistant_content(
                &shown,
                &[],
                "plan-body",
                s,
                k,
            ));
        }
        if cut.is_some() {
            card = card.child(
                button(if self.expanded {
                    "Show less"
                } else {
                    "Show more"
                })
                .on_press(|s: &mut ShellState| s.plans.expanded = !s.plans.expanded),
            );
        }
        let target = plan.clone();
        let blocked = self.sending.is_some()
            || (crate::design_canvas::chrome::chat_active(s) && s.canvas.read_only);
        Some(
            card.child(
                row()
                    .w_full()
                    .gap(5.)
                    .child(button("Request changes").disabled(blocked).on_press_tx(
                        |s: &mut ShellState, tx| {
                            crate::commands::set_chat_mode(s, crate::commands::ChatMode::Interaction("plan"));
                            tx.focus("prompt", false);
                        },
                    ))
                    .child(button("Implement plan").disabled(blocked).on_press(
                        move |s: &mut ShellState| {
                            if s.plans.sending.is_none() && s.plans.active(s) == Some(&target) {
                                s.plans.sending = Some(target.clone());
                                send(ShellCommand::ImplementPlan(target.clone()));
                            }
                        },
                    )),
            ),
        )
    }
}

fn heading(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let rest = line.trim_start_matches('#');
    ((1..=6).contains(&(line.len() - rest.len()))
        && rest.starts_with(char::is_whitespace)
        && !rest.trim().is_empty())
    .then(|| rest.trim())
}

#[test]
fn latest_turn_wins_and_implementation_consumes_only_that_plan() {
    let mut thread = json!({"id":"t","latestTurn":{"turnId":"current"},"proposedPlans":[
        {"id":"a","planMarkdown":"other","updatedAt":"3","turnId":"previous"},
        {"id":"b","planMarkdown":"  # Build\nSteps  ","updatedAt":"2","turnId":"current"}
    ]});
    let plan = Plan::latest(&thread).unwrap();
    assert_eq!(plan.source(), json!({"threadId":"t","planId":"b"}));
    assert_eq!(plan.prompt(), "PLEASE IMPLEMENT THIS PLAN:\n# Build\nSteps");
    thread["proposedPlans"][1]["implementedAt"] = json!("4");
    assert!(Plan::latest(&thread).is_none());
}
