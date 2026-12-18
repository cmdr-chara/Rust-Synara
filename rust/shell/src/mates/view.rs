use super::*;
use crate::{col, el, motion::text_button, picker::PickerModelRow, row, text, type_, El, Kit};
use rune::Tx;

const SHAPES: [(&str, &str); 9] = [
    ("circle", "#1a80fa"),
    ("star", "#9966ff"),
    ("drop", "#ff6b0d"),
    ("hexagon", "#00a6a6"),
    ("pill", "#f6bc19"),
    ("clover", "#2fb36b"),
    ("square", "#8b5cf6"),
    ("triangle", "#1a80fa"),
    ("gem", "#00a6a6"),
];

#[derive(Default)]
pub(super) struct Editor {
    original: Value,
    name: TextEdit,
    role: TextEdit,
    instructions: TextEdit,
    model: Option<PickerModelRow>,
    ask: bool,
    shape: Option<usize>,
    template_color: Option<&'static str>,
    advanced: bool,
    picking_task: bool,
    task_model: Option<PickerModelRow>,
    same_engine: bool,
    chosen: bool,
    projects: Vec<String>,
    paths: TextEdit,
    skills: Vec<Value>,
    remove: bool,
}

pub(crate) fn create(s: &mut ShellState) {
    s.mates.editor = Some(Editor {
        same_engine: true,
        shape: Some(0),
        ..Default::default()
    });
    s.mates.error.clear();
}

fn edit(s: &mut ShellState) {
    let Some(bot) = s.mates.active() else { return };
    s.mates.editor = Some(Editor {
        original: bot.clone(),
        name: TextEdit::new(name(bot)),
        role: TextEdit::new(bot["role"].as_str().unwrap_or_default()),
        instructions: TextEdit::new(bot["instructions"].as_str().unwrap_or_default()),
        ask: bot["autonomy"] == "ask",
        same_engine: !bot["taskModelSelection"].is_object(),
        chosen: bot["scope"]["projects"].is_array(),
        projects: rows(&bot["scope"]["projects"])
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        paths: TextEdit::new(
            rows(&bot["scope"]["paths"])
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        skills: rows(&bot["pinnedSkills"]).to_vec(),
        ..Default::default()
    });
    s.mates.error.clear();
}

impl State {
    pub fn picker_anchor(&self) -> &'static str {
        match &self.editor {
            Some(form) if form.picking_task => "mate-task-model",
            Some(_) => "mate-model",
            None => "model-chip",
        }
    }

    pub fn picker_matches(&self, row: &PickerModelRow) -> bool {
        let model = if let Some(form) = &self.editor {
            let selected = if form.picking_task {
                &form.task_model
            } else {
                &form.model
            };
            if let Some(selected) = selected {
                return selected.instance_id == row.instance_id && selected.slug == row.slug;
            }
            &form.original[if form.picking_task {
                "taskModelSelection"
            } else {
                "modelSelection"
            }]
        } else if let Some(bot) = self.active() {
            &bot["modelSelection"]
        } else {
            return false;
        };
        model["model"] == row.slug
            && model["provider"] == row.provider
            && model["instanceId"].as_str().unwrap_or(&row.provider) == row.instance_id
    }
}

fn show_picker(s: &mut ShellState, tx: &mut Tx, task: bool) {
    if let Some(form) = &mut s.mates.editor {
        form.picking_task = task;
    }
    crate::picker::prepare_open(s);
    s.picker_open = true;
    crate::picker::reveal_active_tab(s, tx);
}

pub(crate) fn pick(s: &mut ShellState, row: &PickerModelRow) -> bool {
    if let Some(editor) = &mut s.mates.editor {
        if editor.picking_task {
            editor.task_model = Some(row.clone());
            editor.same_engine = false;
        } else {
            editor.model = Some(row.clone());
        }
    } else if let Some(bot) = s.mates.active() {
        if let Some(model) = crate::hubs::coordinator_model(s, Some(row)) {
            let payload =
                json!({"id":bot["id"],"expectedRevision":bot["revision"],"modelSelection":model});
            dispatch(s, "bots.update", payload);
        } else {
            s.mates.error = "Choose an available model.".into();
        }
    }
    true
}

fn paths(input: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    for path in input.lines().map(str::trim).filter(|path| !path.is_empty()) {
        if !paths.contains(&path) {
            paths.push(path);
        }
        if paths.len() == 32 {
            break;
        }
    }
    paths
}

fn save(s: &mut ShellState) {
    let Some(form) = &s.mates.editor else { return };
    let original = &form.original;
    if form.remove {
        dispatch(
            s,
            "bots.remove",
            json!({"id":original["id"],"expectedRevision":original["revision"]}),
        );
        return;
    }
    let name = form.name.text.trim();
    let role = form.role.text.trim();
    if name.is_empty()
        || name.chars().count() > 80
        || role.chars().count() > 120
        || form.instructions.text.chars().count() > 16000
    {
        s.mates.error = "Enter a name (1–80 characters), a role up to 120 characters and instructions up to 16,000 characters.".into();
        return;
    }
    let mut payload = json!({"role":role, "instructions":form.instructions.text,
        "autonomy":if form.ask {"ask"} else {"auto"}});
    if original["kind"] != "main" && original["name"] != name {
        payload["name"] = json!(name);
    }
    if original["kind"] != "main" {
        if form.chosen && form.projects.is_empty() {
            s.mates.error = "Choose at least one project.".into();
            return;
        }
        let projects = if form.chosen {
            json!(form.projects)
        } else {
            json!("all")
        };
        payload["scope"] = json!({"projects":projects,"paths":paths(&form.paths.text)});
    }
    payload["pinnedSkills"] = json!(form.skills);
    if form.same_engine && original["taskModelSelection"].is_object() {
        payload["taskModelSelection"] = Value::Null;
    } else if let Some(task) = &form.task_model {
        let Some(selection) = crate::hubs::coordinator_model(s, Some(task)) else {
            s.mates.error = "Choose an available task model.".into();
            return;
        };
        payload["taskModelSelection"] = selection;
    }
    if let Some(index) = form.shape {
        let (shape, color) = SHAPES[index];
        payload["mascot"] = json!({"shape":shape,"color":form.template_color.unwrap_or(color)});
    }
    if form.model.is_some() || original.is_null() {
        let Some(model) = crate::hubs::coordinator_model(s, form.model.as_ref()) else {
            s.mates.error = "Choose an available model.".into();
            return;
        };
        payload["modelSelection"] = model;
    }
    if original.is_null() {
        payload["requestId"] = json!(uuid::Uuid::new_v4().to_string());
        dispatch(s, "bots.create", payload);
    } else {
        payload["id"] = original["id"].clone();
        payload["expectedRevision"] = original["revision"].clone();
        dispatch(s, "bots.update", payload);
    }
}

fn button(label: &str, k: &Kit) -> El {
    text_button(format!("mate-{label}"), label, label, k)
        .focusable(true)
        .press_on_return()
}

fn templates(s: &ShellState, k: &Kit) -> El {
    let mut choices = row().gap(4.);
    for (title,role,shape,color,instructions) in [
        ("Frontend", "Interfaces, components and styles", "clover", "#2fb36b", "You own the user interface. Match the existing components and design tokens, keep it accessible, and check your change in light and dark. Small steps; test what you touch."),
        ("Backend", "APIs, data and services", "square", "#8b5cf6", "You own the server side: APIs, data, jobs. Keep interfaces stable, migrations reversible and errors explicit. Add a test for every behavior you change."),
        ("QA", "Tests and reviews", "hexagon", "#e5484d", "You keep the work honest: write and fix tests, and review what other mates change for bugs and regressions. Report what fails with the command that shows it."),
        ("Docs", "Docs and release notes", "star", "#d9a400", "You keep the docs true: READMEs, guides, release notes. Short sentences, plain words, examples that run."),
        ("iOS", "The iPhone app", "triangle", "#1a80fa", "You own the iPhone app. Follow the Human Interface Guidelines and the existing SwiftUI patterns; run the tests in the simulator before you finish."),
    ] {
        if s.mates.roster.iter().any(|bot| name(bot).eq_ignore_ascii_case(title)) { continue; }
        choices = choices.child(text_button(format!("template-{title}"),&format!("Use {title} template"),title,k)
            .on_press(move |s: &mut ShellState|{
                if let Some(form) = &mut s.mates.editor {
                    form.name = TextEdit::new(title);
                    form.role = TextEdit::new(role);
                    form.instructions = TextEdit::new(instructions);
                    form.shape = SHAPES.iter().position(|v|v.0==shape);
                    form.template_color = Some(color);
                }
            }));
    }
    choices.into()
}

impl Editor {
    fn selection(&self, s: &ShellState) -> Value {
        if !self.original.is_null() && self.model.is_none() {
            self.original["modelSelection"].clone()
        } else {
            crate::hubs::coordinator_model(s, self.model.as_ref()).unwrap_or_default()
        }
    }
}

fn advanced(s: &ShellState, form: &Editor, k: &Kit) -> El {
    let mut body = col().w_full().gap(8.);
    let task_model = form
        .task_model
        .as_ref()
        .map(|model| model.display.as_str())
        .or_else(|| form.original["taskModelSelection"]["model"].as_str())
        .unwrap_or("Choose model");
    let label = if form.same_engine {
        "Same as mate"
    } else {
        task_model
    };
    let mut engine = row().gap(6.).child(
        text_button(
            "mate-task-model".into(),
            "Task model",
            &format!("Task model · {label}"),
            k,
        )
        .on_press_tx(|s: &mut ShellState, tx| show_picker(s, tx, true)),
    );
    if !form.same_engine {
        engine = engine.child(button("Same as mate", k).on_press(|s: &mut ShellState| {
            if let Some(form) = &mut s.mates.editor {
                form.same_engine = true;
                form.task_model = None;
            }
        }));
    }
    body = body.child(engine);
    if form.original["kind"] != "main" {
        body = body.child(
            button(
                if form.chosen {
                    "Chosen projects"
                } else {
                    "All projects"
                },
                k,
            )
            .on_press(|s: &mut ShellState| {
                if let Some(form) = &mut s.mates.editor {
                    form.chosen = !form.chosen;
                }
            }),
        );
        if form.chosen {
            for project in s
                .projects
                .iter()
                .filter(|p| p.kind == "project" || p.kind.is_empty())
            {
                let id = project.id.clone();
                let label = format!(
                    "{} {}",
                    if form.projects.contains(&id) {
                        "Exclude"
                    } else {
                        "Include"
                    },
                    project.name
                );
                body = body.child(
                    text_button(format!("mate-project-{id}"), &label, &label, k).on_press(
                        move |s: &mut ShellState| {
                            if let Some(form) = &mut s.mates.editor {
                                if form.projects.contains(&id) {
                                    form.projects.retain(|v| v != &id);
                                } else {
                                    form.projects.push(id.clone());
                                }
                            }
                        },
                    ),
                );
            }
        }
        body = body.child(crate::hubs::field(
            "Paths",
            60.,
            |s| &mut s.mates.editor.as_mut().unwrap().paths,
            &form.paths,
            s.mates.pending.is_some(),
            k,
        ));
    }
    body = body.child(
        text("Pinned skills")
            .font(type_::ui_sm())
            .color(k.c.text_base),
    );
    let catalog = &s.skill_catalog;
    let mut skills = form.skills.clone();
    for group in &catalog.groups {
        let skill = group.primary();
        if !form.skills.iter().any(|v| v["path"] == skill.path) {
            skills.push(json!({"name":skill.name,"path":skill.path}));
        }
    }
    if let Some(status) = catalog.status() {
        body = body.child(
            text(status)
                .font(type_::ui_sm())
                .color(k.c.text_muted),
        );
    }
    for (index, skill) in skills.into_iter().enumerate() {
        let pinned = form.skills.contains(&skill);
        let display = catalog.groups.iter()
            .find(|group| skill["path"] == group.primary().path)
            .map(|group| group.display())
            .unwrap_or_else(|| skill["name"].as_str().unwrap_or_default());
        let label = format!(
            "{} {}",
            if pinned { "Unpin" } else { "Pin" },
            display
        );
        body = body.child(
            text_button(format!("mate-skill-{index}"), &label, &label, k)
                .disabled(!pinned && form.skills.len() >= 16)
                .on_press(move |s: &mut ShellState| {
                    if let Some(form) = &mut s.mates.editor {
                        if pinned {
                            form.skills.retain(|v| v != &skill);
                        } else {
                            form.skills.push(skill.clone());
                        }
                    }
                }),
        );
    }
    body.into()
}

fn editor(s: &ShellState, form: &Editor, k: &Kit) -> El {
    let new = form.original.is_null();
    let main = form.original["kind"] == "main";
    let busy = s.mates.pending.is_some();
    let mut body = col().w_full().max_w(560.).gap(12.).px(22.).py(18.).child(
        text(if new { "New mate" } else { "Edit mate" })
            .font(type_::ui_lg())
            .color(k.c.text_base),
    );
    if form.remove {
        body = body.child(
            text(format!("Remove {} and its workspace?", form.name.text))
                .font(type_::body())
                .color(k.c.text_base),
        );
    } else if form.advanced {
        body = body.child(advanced(s, form, k));
    } else {
        if new {
            body = body.child(templates(s, k));
        }
        if !main {
            body = body.child(crate::hubs::field(
                "Mate name",
                26.,
                |s| &mut s.mates.editor.as_mut().unwrap().name,
                &form.name,
                busy,
                k,
            ));
            let mut shapes = row().gap(8.);
            for (i, (shape, _)) in SHAPES.iter().enumerate() {
                let selected = form
                    .shape
                    .map(|idx| idx == i)
                    .unwrap_or(form.original["mascot"]["shape"] == *shape || (new && i == 0));
                shapes = shapes.child(
                    el().key(format!("mate-shape-{shape}"))
                        .role("button")
                        .label(format!("Choose {shape}"))
                        .size(42., 42.)
                        .center()
                        .radius(8.)
                        .border(if selected { 2. } else { 0. }, k.c.text_muted)
                        .child(crate::intro_mate_mascot(
                            &format!("mate-icon-{shape}"),
                            shape,
                            32.,
                        ))
                        .on_press(move |s: &mut ShellState| {
                            if let Some(editor) = &mut s.mates.editor {
                                editor.template_color = None;
                                editor.shape = Some(i)
                            }
                        }),
                );
            }
            body = body.child(shapes);
        }
        let model = form.selection(s);
        let model = model["model"].as_str().unwrap_or("Choose model");
        body = body
            .child(crate::hubs::field(
                "Role",
                26.,
                |s| &mut s.mates.editor.as_mut().unwrap().role,
                &form.role,
                busy,
                k,
            ))
            .child(crate::hubs::field(
                "Instructions",
                108.,
                |s| &mut s.mates.editor.as_mut().unwrap().instructions,
                &form.instructions,
                busy,
                k,
            ))
            .child(
                text_button(
                    "mate-model".into(),
                    "Mate model",
                    &format!("Model · {model}"),
                    k,
                )
                .disabled(busy)
                .on_press_tx(|s: &mut ShellState, tx| show_picker(s, tx, false)),
            )
            .child(
                button(
                    if form.ask {
                        "Ask before starting"
                    } else {
                        "Start automatically"
                    },
                    k,
                )
                .disabled(busy)
                .on_press(|s: &mut ShellState| {
                    if let Some(form) = &mut s.mates.editor {
                        form.ask = !form.ask
                    }
                }),
            );
    }
    let mut actions = row().w_full().gap(10.);
    if !form.remove {
        actions = actions.child(
            button(if form.advanced { "General" } else { "Advanced" }, k)
                .disabled(busy)
                .on_press(|s: &mut ShellState| {
                    let Some(form) = &mut s.mates.editor else {
                        return;
                    };
                    form.advanced = !form.advanced;
                    if form.advanced {
                        crate::settings::skills::refresh(s);
                    }
                }),
        );
    }
    if !main && !new && !form.remove {
        actions = actions.child(button("Remove mate", k).disabled(busy).on_press(
            |s: &mut ShellState| {
                if let Some(form) = &mut s.mates.editor {
                    form.remove = true;
                }
            },
        ));
    }
    body.child(
        actions
            .child(el().grow(1.))
            .child(
                button("Cancel", k)
                    .disabled(busy)
                    .on_press(|s: &mut ShellState| {
                        s.mates.editor = None;
                        s.mates.error.clear();
                    }),
            )
            .child(
                button(
                    if form.remove {
                        "Confirm removal"
                    } else if new {
                        "Create mate"
                    } else {
                        "Save mate"
                    },
                    k,
                )
                .disabled(busy)
                .fill(k.c.layer_02)
                .on_press(save),
            ),
    )
    .into()
}

fn sidebar(s: &ShellState, k: &Kit) -> El {
    let mut list = col().w_full().gap(6.);
    let mut section = "";
    for bot in &s.mates.roster {
        let id = bot["id"].as_str().unwrap_or_default().to_owned();
        let active = s.mates.selected == id;
        let group = if bot["kind"] == "main" {
            ""
        } else if bot["pinned"] == true {
            "Pinned"
        } else {
            "My mates"
        };
        if section != group {
            list = list.child(text(group).font(type_::ui_sm()).color(k.c.text_muted));
            section = group;
        }
        let status = bot["status"].as_str().unwrap_or("idle");
        let thread = s.threads.iter().find(|v| bot["threadId"] == v.id);
        let preview = thread.map(|t| t.preview.as_str()).unwrap_or_default();
        let unread = !active && thread.is_some_and(|t| crate::thread_actions::unread(s, t));
        let (mark, kind, content) = sidebar_row(status, preview, unread);
        let line = match kind {
            "waiting" if content.is_empty() => "Needs you".into(),
            "waiting" => format!("Needs you · {content}"),
            _ => content.to_string(),
        };
        let title = name(bot);
        let icon = if bot["kind"] == "main" {
            crate::synmate_mascot(&format!("avatar-{id}"), 36., s.ui_dark_theme())
        } else {
            let shape = bot["mascot"]["shape"]
                .as_str()
                .filter(|v| SHAPES.iter().any(|(key, _)| key == v))
                .unwrap_or("circle");
            crate::intro_mate_mascot(&format!("avatar-{id}"), shape, 36.)
        };
        list = list.child(
            row()
                .key(format!("mate-{id}"))
                .role("button")
                .label(format!("Chat with {title}"))
                .w_full()
                .items_center()
                .radius(8.)
                .px(6.)
                .py(8.)
                .gap(9.)
                .fill(if active {
                    k.c.layer_02
                } else {
                    rune::Color::TRANSPARENT
                })
                .hover_fill(k.c.layer_02)
                .child(icon)
                .child(
                    col()
                        .grow(1.)
                        .min_w(0.)
                        .gap(3.)
                        .child(
                            text(title.to_owned())
                                .font(type_::label_medium())
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .child(
                            text(line)
                                .font(type_::ui_sm())
                                .color(k.c.text_muted)
                                .truncate(),
                        ),
                )
                .child(
                    el().size(if mark.is_empty() { 0. } else { 7. }, 7.)
                        .radius(4.)
                        .fill(crate::theme::of(s.ui_dark_theme()).accent_orange),
                )
                .on_press(move |s: &mut ShellState| {
                    s.mates.editor = None;
                    select(s, &id);
                }),
        );
    }
    col()
        .key("synbot-sidebar")
        .w(crate::SIDEBAR_WIDTH)
        .h_full()
        .fill(crate::theme::of(s.ui_dark_theme()).sidebar)
        .border_sides([0., 0., 1., 0.], k.c.border_base)
        .px(14.)
        .py(12.)
        .gap(10.)
        .child(
            row()
                .items_center()
                .w_full()
                .gap(8.)
                .child(
                    text("Mates")
                        .font(crate::display_font(17.))
                        .color(k.c.text_base),
                )
                .child(
                    text("Beta")
                        .font(type_::mono_caption())
                        .color(k.c.text_muted),
                )
                .child(el().grow(1.))
                .child(
                    text_button("mate-new".into(), "New mate", "+", k)
                        .disabled(!s.mates.initialized)
                        .on_press(create),
                ),
        )
        .child(
            el().grow(1.)
                .min_h(0.)
                .scroll(Default::default())
                .child(list),
        )
        .into()
}

fn submit(s: &mut ShellState, _: &mut Tx) {
    let Some(id) = s.mates.visible_thread() else {
        return;
    };
    let draft = &s.mates.drafts[id].text;
    if draft.trim().is_empty() || s.mates.runtime.is_empty() {
        return;
    }
    let Some(bot) = s.mates.active() else { return };
    let options = commands::ThreadOptions {
        selection: bot["modelSelection"].clone(),
        runtime: s.mates.runtime.clone(),
        interaction: s.mates.interaction.clone(),
    };
    let mut payload = commands::turn_with_options(id, draft, vec![], &options);
    payload["dispatchMode"] = json!("queue");
    dispatch(s, "orchestration.dispatchCommand", payload);
}

fn conversation(s: &ShellState, bot: &Value, k: &Kit) -> El {
    let m = &s.mates;
    let Some(id) = m.visible_thread() else {
        return el();
    };
    let busy = m.pending.is_some();
    let theme = crate::theme::of(s.ui_dark_theme());
    let mut header = row()
        .w_full()
        .items_center()
        .gap(6.)
        .child(
            text(name(bot).to_owned())
                .font(type_::ui_lg())
                .color(k.c.text_base)
                .truncate(),
        )
        .child(el().grow(1.));
    if bot["kind"] != "main" {
        let payload =
            json!({"id":bot["id"],"expectedRevision":bot["revision"],"pinned":bot["pinned"]!=true});
        header = header.child(
            button(
                if bot["pinned"] == true {
                    "Unpin mate"
                } else {
                    "Pin mate"
                },
                k,
            )
            .disabled(busy)
            .on_press(move |s: &mut ShellState| dispatch(s, "bots.update", payload.clone())),
        );
    }
    header = header
        .child(button("Edit mate", k).disabled(busy).on_press(edit))
        .child(
            button(
                if m.activity {
                    "Conversation"
                } else {
                    "Activity"
                },
                k,
            )
            .on_press(|s: &mut ShellState| s.mates.activity = !s.mates.activity),
        );
    let mut list = col().w_full().gap(14.);
    if m.activity {
        for entry in m.tasks.iter().filter(|v| v["botId"] == m.selected) {
            let task = &entry["task"];
            let title = task["title"].as_str().unwrap_or("Task");
            let status = task["state"].as_str().unwrap_or_default();
            let worker = task["workerThreadId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            list = list.child(
                text_button(
                    format!("task-{}", task["id"]),
                    title,
                    &format!("{title} · {status}"),
                    k,
                )
                .disabled(worker.is_empty())
                .on_press_tx(move |s: &mut ShellState, tx| {
                    commands::open_thread(s, worker.clone(), tx)
                }),
            );
            if matches!(
                status,
                "queued" | "starting" | "running" | "working" | "waiting"
            ) {
                let payload = json!({"botId":m.selected,"taskId":task["id"]});
                list = list.child(
                    text_button(
                        format!("stop-{}", task["id"]),
                        &format!("Stop {title}"),
                        "Stop task",
                        k,
                    )
                    .disabled(busy)
                    .on_press(move |s: &mut ShellState| {
                        dispatch(s, "bots.stopAll", payload.clone())
                    }),
                );
            }
        }
        for item in m
            .delegations
            .iter()
            .filter(|d| d["toBotId"] == m.selected || d["fromBotId"] == m.selected)
        {
            list = list.child(
                text(format!(
                    "{} · {}",
                    item["brief"].as_str().unwrap_or_default(),
                    item["state"].as_str().unwrap_or_default()
                ))
                .font(type_::body())
                .color(k.c.text_base)
                .wrap(),
            );
            if !matches!(
                item["state"].as_str(),
                Some("completed" | "failed" | "cancelled" | "awaiting-start")
            ) {
                let payload = json!({"delegationId":item["id"]});
                list = list.child(
                    text_button(
                        format!("cancel-{}", item["id"]),
                        "Cancel delegation",
                        "Cancel delegation",
                        k,
                    )
                    .disabled(busy)
                    .on_press(move |s: &mut ShellState| {
                        dispatch(s, "bots.cancelDelegation", payload.clone())
                    }),
                );
            }
        }
    } else {
        for (i, message) in m.messages.iter().enumerate() {
            list = list.child(crate::workspace_dock::compact_message(
                s,
                k,
                message,
                format!("mate-{id}-{i}"),
            ));
        }
    }
    for card in m.cards.iter().filter(|v| v["botId"] == m.selected) {
        list = list.child(
            text(card["title"].as_str().unwrap_or_default().to_owned())
                .font(type_::body())
                .color(k.c.text_base)
                .wrap(),
        );
        let mut actions = row().gap(6.);
        for option in rows(&card["options"]) {
            let mut payload = json!({"cardId":card["id"],"optionId":option["id"]});
            if let Some(id) = card.get("delegationId") {
                payload["delegationId"] = id.clone();
            }
            let label = option["label"].as_str().unwrap_or_default();
            actions = actions.child(
                text_button(
                    format!("card-{}-{}", card["id"], option["id"]),
                    label,
                    label,
                    k,
                )
                .disabled(busy)
                .on_press(move |s: &mut ShellState| {
                    dispatch(s, "bots.cardAction", payload.clone())
                }),
            );
        }
        list = list.child(actions);
    }
    let mut body = col()
        .key("synbot-main")
        .w_full()
        .max_w(780.)
        .grow(1.)
        .min_h(0.)
        .px(22.)
        .py(16.)
        .gap(12.)
        .child(header)
        .child(
            el().key(format!("mate-history-{id}-{}", m.activity))
                .grow(1.)
                .min_h(0.)
                .scroll(rune::ScrollSpec::stick_bottom())
                .child(list),
        );
    if let Some(panel) = crate::interactions::panel_for(&m.interactions, &theme, |s| {
        (s.surface == "synbot", &mut s.mates.interactions)
    }) {
        body = body.child(panel);
    } else {
        let draft = &m.drafts[id];
        let mut actions = row().gap(8.).items_center().child(el().grow(1.));
        if m.working || matches!(bot["status"].as_str(), Some("working" | "waiting")) {
            let payload = json!({"botId":m.selected});
            actions =
                actions.child(button("Stop mate", k).disabled(busy).on_press(
                    move |s: &mut ShellState| dispatch(s, "bots.stopAll", payload.clone()),
                ));
        }
        let target = id.clone();
        body = body.child(
            row()
                .items_center()
                .w_full()
                .radius(16.)
                .border(1., k.c.border_base)
                .px(12.)
                .py(10.)
                .child(
                    rune::text_input(draft, type_::body())
                        .key(format!("mate-input-{id}"))
                        .label("Mate message")
                        .placeholder(format!("Message {}", m.name()), theme.faint)
                        .grow(1.)
                        .min_w(0.)
                        .h(56.)
                        .color(k.c.text_base)
                        .on_edit(move |s: &mut ShellState| {
                            s.mates.drafts.entry(target.clone()).or_default()
                        })
                        .on_submit(submit),
                )
                .child(
                    actions.child(
                        button("Send message", k)
                            .disabled(busy || m.runtime.is_empty() || draft.text.trim().is_empty())
                            .on_press_tx(submit),
                    ),
                ),
        );
    }
    body.into()
}

fn reload(s: &mut ShellState) {
    s.mates.watching = false;
    poll(s);
}

fn access_gate(s: &ShellState, k: &Kit) -> El {
    let (message, label, action): (&str, &str, fn(&mut ShellState)) = match s.mates.gate.as_deref()
    {
        Some("sign_in_required") => (
            "Sign in to Synara on the computer running Mates.",
            "Sign in",
            |_| commands::send(ShellCommand::SignInSso("google".into())),
        ),
        Some("subscription_required") => ("Mates requires Synara Alto.", "View plans", |s| {
            crate::settings::open_settings_surface(s);
            crate::settings::select_settings_section(s, "alto");
        }),
        _ => (&s.mates.error, "Reload mates", reload),
    };
    let mut gate = col()
        .gap(12.)
        .items_center()
        .child(crate::synmate_mascot(
            "synbot-gate-mascot",
            48.,
            s.ui_dark_theme(),
        ))
        .child(
            text(message.to_string())
                .font(type_::ui_lg())
                .color(k.c.text_base)
                .wrap(),
        )
        .child(button(label, k).on_press(action));
    if label != "Reload mates" {
        gate = gate.child(button("Check again", k).on_press(reload));
    }
    gate.into()
}

pub(crate) fn settings(s: &ShellState, k: &Kit) -> El {
    if gated(s) {
        return access_gate(s, k);
    }
    if !s.mates.initialized {
        return text("Loading mates…")
            .font(type_::body())
            .color(k.c.text_muted)
            .into();
    }
    let settings = &s.mates.settings;
    let busy = s.mates.pending.is_some();
    let mut body = col().gap(10.).w_full();
    if !s.mates.error.is_empty() {
        body = body.child(
            text(s.mates.error.clone())
                .font(type_::body())
                .color(k.c.text_base)
                .wrap(),
        );
    }
    let choice = |key: &'static str, label: &str, value: Value| {
        let selected = settings[key] == value;
        button(label, k)
            .disabled(busy || selected)
            .fill(if selected {
                k.c.layer_02
            } else {
                rune::Color::TRANSPARENT
            })
            .description(if selected { "Selected" } else { "" })
            .on_press(move |s: &mut ShellState| {
                dispatch(s, "bots.updateSettings", json!({(key):value}))
            })
    };
    let mut parallel = row()
        .gap(4.)
        .items_center()
        .child(
            text("Parallel tasks")
                .font(type_::body())
                .color(k.c.text_base),
        )
        .child(el().grow(1.));
    for count in 1..=8 {
        parallel = parallel.child(choice("maxParallelTasks", &count.to_string(), json!(count)));
    }
    let mut controls = vec![row()
        .gap(6.)
        .items_center()
        .child(text("Recaps").font(type_::body()).color(k.c.text_base))
        .child(el().grow(1.))
        .child(choice("recapMode", "Per request", json!("request")))
        .child(choice("recapMode", "Per task", json!("task")))
        .into()];
    for (key, label) in [
        ("controlWithoutAsking", "Control chats without asking"),
        ("mergeProofEnabled", "Require merge proof"),
    ] {
        let enabled = settings[key] == true;
        controls.push(
            row()
                .items_center()
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .child(el().grow(1.))
                .child(
                    rune_kit::Switch::new(enabled)
                        .label(label)
                        .hide_label()
                        .on_toggle(move |s: &mut ShellState| {
                            dispatch(s, "bots.updateSettings", json!({(key):!enabled}))
                        })
                        .build(k)
                        .disabled(busy),
                )
                .into(),
        );
    }
    controls.push(parallel.into());
    body = body.child(crate::settings::set_card(
        "mates-settings",
        k,
        crate::type_scale::ui_density_scale(s.appearance_density),
        controls,
    ));
    for bot in &s.mates.roster {
        let id = bot["id"].as_str().unwrap_or_default().to_owned();
        let label = format!("Edit {}", name(bot));
        body = body.child(
            text_button(format!("settings-mate-{id}"), &label, &label, k).on_press(
                move |s: &mut ShellState| {
                    crate::workspace_sidebar::open_rail_item(s, "synbot");
                    select(s, &id);
                    edit(s);
                },
            ),
        );
    }
    body.into()
}

pub(crate) fn surface(s: &ShellState, k: &Kit) -> El {
    let mut root = row().key("synbot").w_full().grow(1.).fill(k.c.bg_base);
    if !s.sidebar_hidden {
        root = root.child(sidebar(s, k));
    }
    let mut main = col()
        .grow(1.)
        .min_w(0.)
        .h_full()
        .items_center()
        .justify_center();
    if gated(s) {
        main = main.child(access_gate(s, k));
    } else {
        if !s.mates.error.is_empty() {
            main = main
                .child(
                    text(s.mates.error.clone())
                        .font(type_::body())
                        .color(k.c.text_base)
                        .wrap(),
                )
                .child(button("Reload mates", k).on_press(reload));
        }
        if let Some(form) = &s.mates.editor {
            main = main.child(
                el().w_full()
                    .grow(1.)
                    .min_h(0.)
                    .scroll(Default::default())
                    .child(editor(s, form, k)),
            );
        } else if let Some(bot) = s.mates.active() {
            main = main.child(conversation(s, bot, k));
        } else if s.mates.error.is_empty() {
            main = main.child(
                text("Loading mates…")
                    .font(type_::body())
                    .color(k.c.text_muted),
            );
        }
    }
    root.child(main).into()
}
fn sidebar_row<'a>(
    status: &'a str,
    preview: &'a str,
    unread: bool,
) -> (&'static str, &'static str, &'a str) {
    let blank = preview
        .chars()
        .all(|c| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    if status == "waiting" {
        return ("waiting", "waiting", if blank { "" } else { preview });
    }
    let mark = if unread { "unread" } else { "" };
    if status == "working" || blank {
        (mark, "status", status)
    } else {
        (mark, "preview", preview)
    }
}
