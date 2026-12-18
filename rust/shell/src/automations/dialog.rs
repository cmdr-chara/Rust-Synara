use super::*;
use crate::{accounts, hubs::field};
use rune::{PopupItem, PopupMenu, TextEdit};
#[path = "options.rs"]
mod options;

const KINDS: &[(&str, &str)] = &[
    ("manual", "Manual"),
    ("once", "Once"),
    ("hourly", "Hourly"),
    ("daily", "Daily"),
    ("weekdays", "Weekdays"),
    ("weekly", "Weekly"),
    ("custom", "Custom"),
    ("cron", "Cron"),
];
const DAYS: &[&str] = &[
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MODES: &[(&str, &str)] = &[
    ("standalone", "Standalone"),
    ("dedicated", "Dedicated"),
    ("heartbeat", "Heartbeat"),
];
const CHECKOUTS: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("local", "Local"),
    ("worktree", "Worktree"),
];
const TEMPLATES:&[(&str,&str,&str)]=&[
    ("Triage new crashes","Triage crashes","Look for new crashes in $sentry and open a fix PR for the most impactful one."),
    ("Update dependencies","Update dependencies","Check for outdated dependencies, bump the safe minor and patch versions, then run the tests."),
    ("Daily standup summary","Daily summary","Summarize what changed on the main branch in the last 24 hours as a short standup update.")
];

fn label<'a>(options: &'a [(&str, &str)], selected: &str) -> &'a str {
    options
        .iter()
        .find(|(v, _)| *v == selected)
        .map_or("Choose", |(_, name)| name)
}

fn button(id: &str, name: &str, caption: &str, k: &Kit) -> El {
    motion::text_button(
        format!("automation-{id}"),
        name,
        &truncate_chars(caption, 22),
        k,
    )
    .focusable(true)
    .press_on_return()
}

fn menu(id: &'static str, name: &str, caption: &str, k: &Kit) -> El {
    button(id, name, caption, k)
        .border(1., k.c.border_base)
        .on_press_tx(move |s: &mut ShellState, tx| pick(s, id, tx))
}

fn effort_options(s: &ShellState) -> (String, Vec<(String, String)>) {
    let model = &s.automation_form.model;
    let provider = model["provider"].as_str().unwrap_or_default();
    let slug = model["model"].as_str().unwrap_or_default();
    let descriptor = crate::model_traits::runtime_descriptor_for_model(
        &s.model_runtime_descriptors,
        instance(model),
        provider,
        slug,
    );
    let levels = crate::model_traits::effort_levels_for_model(provider, slug, descriptor);
    let choices = levels
        .into_iter()
        .filter(|l| l.control != crate::model_metadata::StaticEffortControl::PromptPrefix)
        .map(|l| (l.value, l.label))
        .collect();
    (
        crate::model_options::primary_effort_key(provider, descriptor),
        choices,
    )
}

fn pick(s: &mut ShellState, id: &'static str, tx: &mut rune::Tx) {
    let f = &s.automation_form;
    if f.picking || f.saving {
        return;
    }
    let mut models = Vec::new();
    let options = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(v, n)| (v.to_string(), n.to_string()))
            .collect::<Vec<_>>()
    };
    let choices = match id {
        "template" => TEMPLATES
            .iter()
            .map(|(name, _, _)| (name.to_string(), name.to_string()))
            .collect(),
        "project" => s
            .projects
            .iter()
            .filter(|p| s.project_in_space(p))
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect(),
        "target" => s
            .threads
            .iter()
            .filter(|t| {
                t.project_id == f.project && t.archived_at.is_empty() && t.deleted_at.is_empty()
            })
            .map(|t| (t.id.clone(), t.title.clone()))
            .collect(),
        "schedule" => options(KINDS),
        "day" => DAYS
            .iter()
            .enumerate()
            .map(|(i, d)| (i.to_string(), d.to_string()))
            .collect(),
        "mode" => options(MODES),
        "checkout" => options(CHECKOUTS),
        "effort" => effort_options(s).1,
        "model" => {
            models = accounts::account_models(s);
            models
                .iter()
                .enumerate()
                .map(|(i, (name, _))| (i.to_string(), name.clone()))
                .collect()
        }
        "runtime" => options(&[
            ("approval-required", "Approval required"),
            ("full-access", "Full access"),
        ]),
        "notifications" => options(&[
            ("all", "All runs"),
            ("failed-runs-only", "Failed runs only"),
        ]),
        "failures" => options(&[
            ("1", "Stop after 1 failure"),
            ("3", "Stop after 3 failures"),
            ("5", "Stop after 5 failures"),
            ("never", "Keep running"),
        ]),
        _ => return,
    };
    if choices.is_empty() {
        s.automation_form.error = "No available choices in this project.".into();
        return;
    }
    let items = choices
        .iter()
        .enumerate()
        .map(|(i, (_, n))| PopupItem::new(i.to_string(), n.clone()));
    s.automation_form.picking = true;
    tx.popup_menu(
        PopupMenu::new().items(items),
        format!("automation-{id}"),
        move |s: &mut ShellState, choice, _| {
            s.automation_form.picking = false;
            let Some(i) = choice.and_then(|v| v.parse::<usize>().ok()) else {
                return;
            };
            let Some((v, _)) = choices.get(i) else {
                return;
            };
            if id == "project" {
                let f = &s.automation_form;
                if same_model(&f.model, &project_default(s, &f.project)) {
                    s.automation_form.model = project_default(s, v);
                }
            }
            let effort_key = (id == "effort").then(|| effort_options(s).0);
            let f = &mut s.automation_form;
            f.error.clear();
            match id {
                "template" => {
                    f.name = TextEdit::new(TEMPLATES[i].1);
                    f.prompt = TextEdit::new(TEMPLATES[i].2);
                }
                "project" => {
                    f.project = v.clone();
                    f.target.clear();
                }
                "target" => f.target = v.clone(),
                "schedule" => f.kind = v.clone(),
                "day" => f.day = i,
                "mode" => f.mode = v.clone(),
                "checkout" => f.checkout = v.clone(),
                "model" => {
                    let selected = &models[i].1;
                    if instance(&f.model) != selected.instance_id
                        || f.model["model"] != selected.slug
                        || f.model["provider"] != selected.provider
                    {
                        f.model = selection(selected);
                    }
                }
                "effort" => {
                    if let Some(key) = effort_key {
                        let provider = f.model["provider"].as_str().unwrap_or_default();
                        let options = crate::model_options::merge_option_patch(
                            provider,
                            f.model.get("options"),
                            vec![(key, Some(json!(v)))],
                        );
                        f.model["options"] = json!(options);
                    }
                }
                "runtime" => f.runtime = v.clone(),
                "notifications" => f.notifications = v.clone(),
                "failures" => f.failures = v.parse().ok(),
                _ => {}
            }
        },
    );
}

fn controls(s: &ShellState, k: &Kit) -> El {
    let f = &s.automation_form;
    let project = s
        .projects
        .iter()
        .find(|p| p.id == f.project)
        .map_or("Project", |p| p.name.as_str());
    let model = format!(
        "{} · {}",
        instance(&f.model),
        f.model["model"].as_str().unwrap_or("Model")
    );
    let mut scope = row().key("automation-scope").items_center().gap(6.);
    if f.original.is_null() {
        scope = scope.child(menu("project", "Automation project", project, k));
    } else {
        scope = scope.child(
            text(truncate_chars(project, 16))
                .font(type_::body())
                .color(k.c.text_muted),
        );
    }
    scope = scope
        .child(menu(
            "checkout",
            "Checkout",
            label(CHECKOUTS, &f.checkout),
            k,
        ))
        .child(menu("schedule", "Schedule", label(KINDS, &f.kind), k));
    if f.kind == "weekly" {
        scope = scope.child(menu("day", "Day of week", DAYS[f.day], k));
    }
    let mut schedule = row()
        .key("automation-clock")
        .items_center()
        .gap(8.)
        .w_full();
    match f.kind.as_str() {
        "once" => {
            schedule = schedule.child(field(
                "Local run time",
                22.,
                |s| &mut s.automation_form.once,
                &f.once,
                f.saving,
                k,
            ))
        }
        "custom" => {
            schedule = schedule
                .child(el().grow(1.).child(field(
                    "Interval",
                    22.,
                    |s| &mut s.automation_form.amount,
                    &f.amount,
                    f.saving,
                    k,
                )))
                .child(
                    button(
                        "unit",
                        "Interval unit",
                        if f.seconds { "Seconds" } else { "Minutes" },
                        k,
                    )
                    .on_press(|s: &mut ShellState| {
                        s.automation_form.seconds = !s.automation_form.seconds
                    }),
                )
        }
        "manual" | "hourly" => (),
        _ => {
            let timing = if f.kind == "cron" {
                field(
                    "Cron expression",
                    22.,
                    |s| &mut s.automation_form.cron,
                    &f.cron,
                    f.saving,
                    k,
                )
            } else {
                field(
                    "Time of day",
                    22.,
                    |s| &mut s.automation_form.time,
                    &f.time,
                    f.saving,
                    k,
                )
            };
            schedule = schedule
                .child(el().w(212.).child(timing))
                .child(el().grow(1.).child(field(
                    "Timezone",
                    22.,
                    |s| &mut s.automation_form.zone,
                    &f.zone,
                    f.saving,
                    k,
                )));
        }
    }
    let mut execution = row()
        .key("automation-execution")
        .items_center()
        .gap(6.)
        .child(menu("model", "Automation model", &model, k))
        .child(menu("mode", "Run mode", label(MODES, &f.mode), k))
        .child(menu(
            "runtime",
            "Permissions",
            if f.runtime == "full-access" {
                "Full access"
            } else {
                "Approval required"
            },
            k,
        ));
    let (key, levels) = effort_options(s);
    if !levels.is_empty() {
        let value = f.model["options"][&key].as_str().unwrap_or("");
        let caption = levels
            .iter()
            .find(|(id, _)| id == value)
            .map_or("Effort", |(_, name)| name);
        execution = execution.child(menu("effort", "Automation effort", caption, k));
    }
    if f.mode == "heartbeat" {
        let title = s.threads.iter().find(|t| t.id == f.target).map_or(
            if f.promotes_draft() {
                "New chat"
            } else {
                "Choose chat"
            },
            |t| t.title.as_str(),
        );
        execution = execution.child(menu("target", "Target chat", title, k));
    }
    let failures = f.failures.map_or("Keep running".into(), |n| {
        format!("Stop after {n} failure{}", if n == 1 { "" } else { "s" })
    });
    col()
        .gap(10.)
        .w_full()
        .child(scope)
        .child(schedule)
        .child(execution)
        .children(options::controls(s, k))
        .child(
            row()
                .key("automation-limits")
                .w_full()
                .items_center()
                .gap(8.)
                .child(el().w(120.).child(field(
                    "Run limit",
                    22.,
                    |s| &mut s.automation_form.iterations,
                    &f.iterations,
                    f.saving,
                    k,
                )))
                .child(el().grow(1.).child(field(
                    "Stop when",
                    22.,
                    |s| &mut s.automation_form.stop_when,
                    &f.stop_when,
                    f.saving,
                    k,
                ))),
        )
        .child(
            row()
                .key("automation-policies")
                .items_center()
                .gap(8.)
                .child(menu(
                    "notifications",
                    "Notifications",
                    if f.notifications == "all" {
                        "All runs"
                    } else {
                        "Failed runs only"
                    },
                    k,
                ))
                .child(menu("failures", "Failure policy", &failures, k))
                .child(
                    button(
                        "enabled",
                        "Enable automation",
                        if f.enabled { "Active" } else { "Paused" },
                        k,
                    )
                    .on_press(|s: &mut ShellState| {
                        s.automation_form.enabled = !s.automation_form.enabled
                    }),
                ),
        )
}

pub(crate) fn automation_dialog_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let f = &s.automation_form;
    let width = 768f32.min(win_w - 32.);
    let height = (580. + 52. * f.warnings().len() as f32).min(win_h - 32.);
    let mut card = motion::dialog_pop_motion(
        col()
            .key("automation-dialog-card")
            .modal(true, Form::dismiss)
            .w(width)
            .h(height)
            .radius(14.)
            .fill(k.c.layer_01)
            .border(1., k.c.border_base)
            .px(20.)
            .py(18.)
            .gap(12.),
    );
    let cancel = button("dialog-cancel", "Cancel", "Cancel", k)
        .disabled(f.saving || f.picking)
        .on_press(Form::dismiss);
    let mut footer = row()
        .key("automation-footer")
        .w_full()
        .gap(6.)
        .items_center();
    card = card
        .child(
            row()
                .key("automation-heading")
                .w_full()
                .items_center()
                .gap(8.)
                .child(
                    rune::text_input(&f.name, display_font(18.))
                        .key("automation-name-input")
                        .label("Automation title")
                        .grow(1.)
                        .h(30.)
                        .color(k.c.text_base)
                        .placeholder("Automation title", k.c.text_muted)
                        .disabled(f.saving)
                        .on_edit(|s: &mut ShellState| &mut s.automation_form.name),
                )
                .child(menu("template", "Use template", "Use template", k))
                .child(
                    button("dialog-close", "Close", "×", k)
                        .disabled(f.saving || f.picking)
                        .on_press(Form::dismiss),
                ),
        )
        .child(
            col()
                .key("automation-body")
                .w_full()
                .grow(1.)
                .h(0.)
                .min_h(0.)
                .scroll(rune::ScrollSpec::default())
                .gap(12.)
                .child(
                    rune::text_input(&f.prompt, type_::body())
                        .key("automation-prompt-input")
                        .label("Automation prompt")
                        .w_full()
                        .h(136.)
                        .color(k.c.text_base)
                        .placeholder(
                            "Add prompt e.g. look for crashes in $sentry",
                            k.c.text_muted,
                        )
                        .disabled(f.saving)
                        .on_edit(|s: &mut ShellState| &mut s.automation_form.prompt),
                )
                .child(controls(s, k))
                .children(
                    f.warnings()
                        .into_iter()
                        .map(|(id, message)| warning(f, id, message, k)),
                ),
        );
    if !f.error.is_empty() {
        card = card.child(
            text(f.error.clone())
                .font(type_::body())
                .color(k.c.text_base)
                .wrap()
                .w_full(),
        );
    }
    let action = if f.saving {
        "Saving…"
    } else if f.picking {
        "Choosing…"
    } else if f.original.is_null() {
        "Create"
    } else {
        "Save"
    };
    footer = footer.child(el().grow(1.)).child(cancel).child(
        button("dialog-create", action, action, k)
            .disabled(f.saving || f.picking || f.needs_acknowledgement())
            .border(1., k.c.border_base)
            .on_press(Form::submit),
    );
    el().key("automation-dialog-overlay")
        .pin(Some(0.), Some(0.), Some(0.), Some(0.))
        .fill(crate::theme::c(if s.ui_dark_theme() {
            "#00000066"
        } else {
            "#00000033"
        }))
        .child(
            el().key("automation-dialog-pos")
                .pin(
                    Some((win_w - width) * 0.5),
                    Some((win_h - height) * 0.5),
                    None,
                    None,
                )
                .child(card.child(footer)),
        )
}

fn warning(form: &Form, id: &'static str, message: &'static str, k: &Kit) -> El {
    let title = match id {
        "attachments-not-persisted" => "Composer context is not persisted",
        "missing-schedule" => "Manual runs only",
        "fast-recurring-interval" => "Fast recurring loop",
        "full-access" => "Full access",
        "local-checkout" if form.checkout == "auto" => "Auto fallback may use local checkout",
        "local-checkout" => "Local checkout",
        "worktree-cleanup" => "Worktree cleanup",
        "generated-low-confidence" => "Review generated fields",
        "skill-reference" => "Skill reference kept in prompt",
        _ => id,
    };
    let mut line = row()
        .key(format!("automation-warning-{id}"))
        .gap(8.)
        .w_full();
    if Form::blocking(id) {
        let checked = form.acknowledged.contains(id);
        line = line.child(
            el().key(format!("automation-ack-{id}"))
                .role("button")
                .label(format!("Acknowledge {title}"))
                .checked(checked)
                .focusable(true)
                .press_on_return()
                .disabled(form.saving)
                .size(18., 18.)
                .radius(4.)
                .border(1., k.c.border_strong)
                .center()
                .children(checked.then(|| {
                    rune::icon(&crate::central_icons::CI_CHECK_CIRCLE, 14.).color(k.c.text_base)
                }))
                .on_press(move |s: &mut ShellState| {
                    let ids = &mut s.automation_form.acknowledged;
                    if !ids.remove(id) {
                        ids.insert(id);
                    }
                }),
        );
    }
    line.child(
        col()
            .grow(1.)
            .min_w(0.)
            .gap(2.)
            .child(text(title).font(type_::label_medium()).color(k.c.text_base))
            .child(
                text(message)
                    .wrap()
                    .w_full()
                    .font(type_::ui_sm())
                    .color(k.c.text_muted),
            ),
    )
    .into()
}
