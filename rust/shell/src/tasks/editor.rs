use super::model::Status;
use super::*;
use crate::commands::{ShellCommand, ThreadOptions};
use crate::state::StickyModelSelection;
use rune::{PopupItem, PopupMenu, TextEdit, Tx};

pub struct Editor {
    pub(super) task: Todo,
    title: TextEdit,
    notes: TextEdit,
    due: TextEdit,
    prompt: TextEdit,
    priority: String,
    project: Option<String>,
    existing: Option<String>,
    model: Option<StickyModelSelection>,
    delegate: bool,
    approval: bool,
    picking: bool,
}

pub enum Action {
    Create {
        payload: Value,
        inbox: bool,
        delegate: bool,
        original: String,
    },
    Update(Value),
    Delete,
    Delegate {
        task: Todo,
        project: String,
        existing: Option<String>,
        prompt: String,
        options: ThreadOptions,
    },
}

pub struct Request {
    pub id: String,
    pub action: Action,
}

impl Request {
    pub(crate) fn finish(self, s: &mut ShellState, tx: &mut Tx, result: Result<Value, String>) {
        s.task_pending.remove(&self.id);
        let row = match result {
            Ok(row) => row,
            Err(e) => {
                commands::push_error_toast(s, "Task update failed", &e);
                return;
            }
        };
        if let Action::Create {
            inbox,
            delegate,
            original,
            ..
        } = self.action
        {
            let field = if inbox {
                &mut s.inbox_input
            } else {
                &mut s.task_input
            };
            if field.text == original {
                *field = TextEdit::new("")
            }
            if delegate && s.surface == if inbox { "inbox" } else { "tasks" } {
                let Some(t) = Todo::parse(&row) else { return };
                if inbox || s.tasks_view == "kanban" {
                    s.surface = "tasks".into();
                    s.tasks_view = "list".into();
                    s.kanban_project_id = None;
                }
                open(s, &t, true, tx);
            }
        } else if s.task_editor.as_ref().is_some_and(|e| e.task.id == self.id) {
            s.task_editor = None;
        }
    }
}

fn submit(s: &mut ShellState, id: &str, action: Action) {
    if s.task_pending.insert(id.to_owned()) {
        commands::send(ShellCommand::Task(Request {
            id: id.to_owned(),
            action,
        }));
    }
}

pub(super) fn create(s: &mut ShellState, inbox: bool, delegate: bool) -> bool {
    let original = if inbox {
        &s.inbox_input.text
    } else {
        &s.task_input.text
    };
    let title = original.trim();
    if title.is_empty() {
        return false;
    }
    let mut payload = json!({"id":uuid::Uuid::new_v4().to_string(),"title":title});
    if inbox {
        payload["dueDate"] = json!(chrono::Local::now().date_naive().to_string())
    } else if super::kanban_project_selected(s) {
        payload["projectId"] = json!(s.kanban_project_id)
    }
    submit(
        s,
        if inbox { "new-inbox" } else { "new-task" },
        Action::Create {
            payload,
            inbox,
            delegate,
            original: original.clone(),
        },
    );
    true
}

pub(super) fn open(s: &mut ShellState, t: &Todo, delegate: bool, tx: &mut Tx) {
    if s.task_pending.contains(&t.id) {
        return;
    }
    let project = t.project_id.clone().or_else(|| {
        s.draft_project()
            .or_else(|| s.projects.iter().find(|p| s.project_in_space(p)))
            .map(|p| p.id.clone())
    });
    let notes = t.notes.as_deref().unwrap_or_default();
    let description = notes.trim();
    let prompt = if description.is_empty() {
        t.title.clone()
    } else {
        format!("{}\n\n{description}", t.title)
    };
    s.task_editor = Some(Editor {
        task: t.clone(),
        title: TextEdit::new(&t.title),
        notes: TextEdit::new(notes),
        due: TextEdit::new(t.due_date.as_deref().unwrap_or_default()),
        prompt: TextEdit::new(&prompt),
        priority: t.priority.clone(),
        project: if delegate {
            project
        } else {
            t.project_id.clone()
        },
        model: crate::accounts::independent_draft_model(s),
        existing: None,
        delegate,
        approval: s.runtime_mode != "full-access",
        picking: false,
    });
    tx.focus(
        if delegate {
            "task-prompt"
        } else {
            "task-title"
        },
        true,
    );
}

pub(super) fn toggle(s: &mut ShellState, t: &Todo) {
    submit(
        s,
        &t.id,
        Action::Update(json!({"id":t.id,"completed":!t.done()})),
    );
}

pub(super) fn menu(s: &mut ShellState, id: &str, tx: &mut Tx) {
    let Some(t) = s.todos.iter().find(|t| t.id == id).cloned() else {
        return;
    };
    let mut items = vec![PopupItem::new("rename", "Rename")];
    let status = t.status(s);
    if t.thread(s).is_some() {
        items.push(PopupItem::new("open", "Open chat"))
    } else if !t.done() && matches!(status, Status::Todo | Status::Missing) {
        items.push(PopupItem::new("delegate", "Delegate"))
    }
    if t.thread_id.is_some()
        && !matches!(status, Status::Starting | Status::Loading | Status::Running)
    {
        items.push(PopupItem::new("unlink", "Unlink chat"));
    }
    items.push(PopupItem::new(
        "toggle",
        if t.done() {
            "Mark as not done"
        } else {
            "Mark as done"
        },
    ));
    items.push(PopupItem::new("delete", "Delete"));
    tx.popup_menu(
        PopupMenu::new().items(items),
        format!("task-more-{id}"),
        move |s: &mut ShellState, choice, tx| match choice.as_deref() {
            Some("rename") => open(s, &t, false, tx),
            Some("open") => {
                if let Some(id) = &t.thread_id {
                    commands::open_thread(s, id.clone(), tx)
                }
            }
            Some("delegate") => open(s, &t, true, tx),
            Some("unlink") => submit(
                s,
                &t.id,
                Action::Update(json!({"id":t.id,"threadId":null,"expectedThreadId":t.thread_id})),
            ),
            Some("toggle") => toggle(s, &t),
            Some("delete") => submit(s, &t.id, Action::Delete),
            _ => {}
        },
    );
}

fn save(s: &mut ShellState) {
    let Some(e) = &s.task_editor else { return };
    // Native menus deliver their choice asynchronously, even after dismissal.
    if e.picking || s.task_pending.contains(&e.task.id) {
        return;
    }
    let id = e.task.id.clone();
    if !e.delegate {
        if e.title.text.trim().is_empty() {
            return;
        }
        let date = e.due.text.trim();
        let mut patch = json!({"id":id,"title":e.title.text.trim(),"notes":e.notes.text,"priority":e.priority,
            "dueDate":(!date.is_empty()).then_some(date)});
        if e.project != e.task.project_id {
            patch["expectedProjectId"] = json!(e.task.project_id);
            patch["expectedThreadId"] = json!(e.task.thread_id);
            patch["projectId"] = json!(e.project);
        }
        submit(s, &id, Action::Update(patch));
        return;
    }
    let Some(project) = e.project.clone() else {
        commands::push_error_toast(s, "Choose a project", "Select a workspace for this task.");
        return;
    };
    let prompt = e.prompt.text.trim().to_owned();
    if prompt.is_empty() {
        return;
    }
    let options = if let Some(existing) = &e.existing {
        let Some(t) = s
            .threads
            .iter()
            .find(|t| t.id == *existing && t.project_id == project)
        else {
            return;
        };
        ThreadOptions {
            selection: t.model_selection.clone(),
            runtime: t.runtime_mode.clone(),
            interaction: t.interaction_mode.clone(),
        }
    } else {
        let Some(m) = &e.model else {
            commands::push_error_toast(s, "Choose a model", "No provider available.");
            return;
        };
        let mut selection =
            json!({"provider":m.provider,"instanceId":m.instance_id,"model":m.slug});
        if let Some(opts) = &m.options {
            selection["options"] = opts.clone()
        }
        ThreadOptions {
            selection,
            runtime: if e.approval {
                "approval-required"
            } else {
                "full-access"
            }
            .into(),
            interaction: "default".into(),
        }
    };
    submit(
        s,
        &id,
        Action::Delegate {
            task: e.task.clone(),
            project,
            existing: e.existing.clone(),
            prompt,
            options,
        },
    );
}

fn pick(s: &mut ShellState, tx: &mut Tx, kind: &'static str) {
    let Some(e) = &mut s.task_editor else { return };
    if e.picking || s.task_pending.contains(&e.task.id) {
        return;
    }
    e.picking = true;
    let id = e.task.id.clone();
    let delegate = e.delegate;
    let project = e.project.clone();
    let mut choices = Vec::new();
    let models = crate::accounts::account_models(s);
    match kind {
        "project" => {
            if !delegate {
                choices.push((String::new(), "No project".to_string()))
            }
            choices.extend(
                s.projects
                    .iter()
                    .filter(|p| s.project_in_space(p))
                    .map(|p| (p.id.clone(), p.name.clone())),
            );
        }
        "chat" => {
            choices.push((String::new(), "New chat".to_string()));
            choices.extend(
                s.threads
                    .iter()
                    .filter(|t| {
                        Some(&t.project_id) == project.as_ref()
                            && available_chat(s, &t.id)
                            && !s
                                .todos
                                .iter()
                                .any(|task| !task.done() && task.thread_id.as_ref() == Some(&t.id))
                    })
                    .map(|t| (t.id.clone(), t.title.clone())),
            );
        }
        "model" => choices.extend(
            models
                .iter()
                .enumerate()
                .map(|(i, (name, _))| (i.to_string(), name.clone())),
        ),
        _ => choices
            .extend(["none", "low", "medium", "high", "urgent"].map(|v| (v.into(), v.into()))),
    }
    let items = choices
        .iter()
        .enumerate()
        .map(|(i, (_, name))| PopupItem::new(i.to_string(), name.clone()));
    tx.popup_menu(
        PopupMenu::new().items(items),
        format!("task-{kind}"),
        move |s: &mut ShellState, choice, _| {
            let Some(e) = s.task_editor.as_mut().filter(|e| e.task.id == id) else {
                return;
            };
            e.picking = false;
            let Some(idx) = choice.and_then(|v| v.parse::<usize>().ok()) else {
                return;
            };
            let Some((key, _)) = choices.get(idx) else {
                return;
            };
            let value = (!key.is_empty()).then(|| key.clone());
            match kind {
                "project" => {
                    e.project = value;
                    e.existing = None
                }
                "chat" => e.existing = value,
                "model" => e.model = models.get(idx).map(|(_, m)| m.clone()),
                _ => e.priority = key.clone(),
            }
        },
    );
}

fn field(
    k: &Kit,
    key: &'static str,
    label: &'static str,
    read: fn(&mut Editor) -> &mut TextEdit,
    current: &TextEdit,
    multi: bool,
) -> El {
    let input = rune::text_input(current, type_::body())
        .key(key)
        .label(label)
        .placeholder(label, k.c.text_faint)
        .on_edit(move |s: &mut ShellState| read(s.task_editor.as_mut().unwrap()))
        .on_input_key(move |s: &mut ShellState, ev: &rune::KeyEvent, _: &mut Tx| {
            if ev.key == rune::Key::Escape {
                s.task_editor = None;
                return true;
            }
            if ev.key == rune::Key::Enter && (!multi || ev.mods.cmd || ev.mods.ctrl) {
                save(s);
                return true;
            }
            false
        });
    let input = if multi { input } else { input.single_line() };
    el().w_full()
        .min_h(if multi { 64. } else { 30. })
        .px(8.)
        .py(6.)
        .radius(6.)
        .fill(k.c.bg_base)
        .child(input.grow(1.).into())
}

pub(super) fn panel(s: &ShellState, k: &Kit, e: &Editor) -> El {
    let mut panel = col()
        .key("task-editor")
        .w_full()
        .gap(8.)
        .px(12.)
        .py(12.)
        .radius(12.)
        .fill(k.c.layer_01);
    if e.delegate {
        panel = panel
            .child(
                text(e.task.title.clone())
                    .font(type_::title())
                    .color(k.c.text_base),
            )
            .child(field(
                k,
                "task-prompt",
                "Task prompt",
                |e| &mut e.prompt,
                &e.prompt,
                true,
            ));
    } else {
        panel = panel
            .child(field(
                k,
                "task-title",
                "Task title",
                |e| &mut e.title,
                &e.title,
                false,
            ))
            .child(field(
                k,
                "task-notes",
                "Notes",
                |e| &mut e.notes,
                &e.notes,
                true,
            ))
            .child(field(
                k,
                "task-date",
                "Due date (YYYY-MM-DD)",
                |e| &mut e.due,
                &e.due,
                false,
            ));
    }
    let option = |kind: &'static str, label: &str, value: &str| {
        button(format!("task-{kind}"), label, value, k)
            .on_press_tx(move |s: &mut ShellState, tx| pick(s, tx, kind))
    };
    let project = s
        .projects
        .iter()
        .find(|p| Some(&p.id) == e.project.as_ref())
        .map_or("Choose project", |p| p.name.as_str());
    let mut controls = row().items_center().gap(6.);
    if e.task.thread_id.is_none() || e.delegate {
        controls = controls.child(option("project", "Task project", project))
    }
    if e.delegate {
        let chat = s
            .threads
            .iter()
            .find(|t| Some(&t.id) == e.existing.as_ref())
            .map_or("New chat", |t| t.title.as_str());
        controls = controls.child(option("chat", "Target chat", chat));
        if e.existing.is_none() {
            panel = panel.child(controls);
            controls = row()
                .items_center()
                .gap(6.)
                .child(option(
                    "model",
                    "Task model",
                    e.model.as_ref().map_or("Choose model", |m| m.slug.as_str()),
                ))
                .child(
                    button(
                        "task-runtime".into(),
                        "Task permissions",
                        if e.approval {
                            "Approval required"
                        } else {
                            "Full access"
                        },
                        k,
                    )
                    .on_press(|s: &mut ShellState| {
                        if let Some(e) = &mut s.task_editor {
                            e.approval = !e.approval
                        }
                    }),
                );
        }
    } else {
        controls = controls.child(option(
            "priority",
            "Priority",
            &format!("Priority · {}", e.priority),
        ))
    }
    let label = if e.picking {
        "Choosing…"
    } else if s.task_pending.contains(&e.task.id) {
        "Saving…"
    } else if e.delegate {
        "Start task"
    } else {
        "Save task"
    };
    panel.child(controls).child(
        row()
            .gap(6.)
            .items_center()
            .child(
                button("task-cancel".into(), "Cancel", "Cancel", k)
                    .on_press(|s: &mut ShellState| s.task_editor = None),
            )
            .child(button("task-save".into(), label, label, k).on_press(save)),
    )
}
