use crate::{col, el, row, text, type_, El, Kit, ShellState};

pub(super) fn kanban_project_selected(s: &ShellState) -> bool {
    if s.tasks_view != "kanban" {
        return false;
    }
    let Some(project_id) = s.kanban_project_id.as_deref() else {
        return false;
    };
    s.projects.iter().any(|project| project.id == project_id)
}

mod editor;
mod model;
use crate::{commands, state::ThreadRow};
pub(crate) use editor::{Action, Editor, Request};
pub(crate) use model::{apply_events, available_chat, Todo};
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Load {
    Loading,
    Ready,
    Failed,
}

fn button(key: String, label: &str, title: &str, k: &Kit) -> El {
    crate::motion::text_button(key, label, title, k)
        .focusable(true)
        .press_on_return()
}

fn quick_add(s: &ShellState, k: &Kit, inbox: bool) -> El {
    let key = if inbox {
        "inbox-task-input"
    } else {
        "task-input"
    };
    let placeholder = if inbox {
        "Add a task for today, or press Tab to hand it to an agent"
    } else {
        "Add a task, or press Tab to hand it to an agent"
    };
    row()
        .key("tasks-add")
        .w_full()
        .min_h(42.)
        .px(12.)
        .items_center()
        .gap(12.)
        .child(el().size(18., 18.).radius(9.).border(1.5, k.c.border_base))
        .child(
            rune::text_input(
                if inbox { &s.inbox_input } else { &s.task_input },
                type_::body(),
            )
            .single_line()
            .key(key)
            .label("New task")
            .grow(1.)
            .placeholder(placeholder, k.c.text_faint)
            .on_edit(move |s: &mut ShellState| {
                if inbox {
                    &mut s.inbox_input
                } else {
                    &mut s.task_input
                }
            })
            .on_input_key(
                move |s: &mut ShellState, ev: &rune::KeyEvent, _: &mut rune::Tx| {
                    ev.key == rune::Key::Tab
                        && !ev.mods.shift
                        && !ev.mods.ctrl
                        && editor::create(s, inbox, true)
                },
            )
            .on_submit(move |s: &mut ShellState, _| {
                editor::create(s, inbox, false);
            })
            .into(),
        )
}

fn task_row(s: &ShellState, k: &Kit, t: &Todo, card: bool) -> El {
    let status = t.status(s);
    let id = t.id.clone();
    let key = if card {
        format!("kanban-card-{}", id.chars().take(8).collect::<String>())
    } else {
        format!("todo-{id}")
    };
    let toggle_id = id.clone();
    let open_id = id.clone();
    let menu_id = id.clone();
    let mut line = row().w_full().items_center().gap(8.);
    let title = t.title.clone();
    let label = if t.done() { "Reopen" } else { "Complete" };
    line = line.child(
        el().role("button")
            .label(format!("{label} {title}"))
            .focusable(true)
            .press_on_return()
            .child(task_circle_glyph(t.done(), k))
            .on_press(move |s: &mut ShellState| {
                if let Some(t) = s.todos.iter().find(|t| t.id == toggle_id).cloned() {
                    editor::toggle(s, &t)
                }
            }),
    );
    let mut info = col().shrink().min_w(0.).grow(1.).gap(2.).child(
        text(title.clone())
            .font(type_::body())
            .color(if t.done() {
                k.c.text_muted
            } else {
                k.c.text_base
            })
            .truncate(),
    );
    let mut meta = Vec::new();
    if !status.label().is_empty() {
        meta.push(status.label())
    }
    if !matches!(t.priority.as_str(), "" | "none") {
        meta.push(&t.priority)
    }
    if let Some(d) = &t.due_date {
        meta.push(d)
    }
    if !meta.is_empty() {
        info = info.child(
            text(meta.join(" · "))
                .font(type_::ui_sm())
                .color(k.c.text_muted)
                .truncate(),
        )
    }
    line = line.child(
        info.role("button")
            .label(format!("Edit {title}"))
            .focusable(true)
            .press_on_return()
            .on_press_tx(move |s: &mut ShellState, tx| {
                if let Some(t) = s.todos.iter().find(|t| t.id == open_id).cloned() {
                    editor::open(s, &t, false, tx)
                }
            }),
    );
    if !card {
        if let Some(thread) = t.thread(s) {
            let target = thread.id.clone();
            line = line.child(
                button(format!("task-open-{id}"), "Open chat", "Open chat", k).on_press_tx(
                    move |s: &mut ShellState, tx| commands::open_thread(s, target.clone(), tx),
                ),
            );
        } else if matches!(status, model::Status::Todo | model::Status::Missing) {
            let target = id.clone();
            line = line.child(
                button(format!("task-delegate-{id}"), "Delegate", "Delegate", k).on_press_tx(
                    move |s: &mut ShellState, tx| {
                        if let Some(t) = s.todos.iter().find(|t| t.id == target).cloned() {
                            editor::open(s, &t, true, tx)
                        }
                    },
                ),
            );
        }
    }
    line = line.child(
        button(
            format!("task-more-{id}"),
            &format!("Actions for {title}"),
            "…",
            k,
        )
        .on_press_tx(move |s: &mut ShellState, tx| editor::menu(s, &menu_id, tx)),
    );
    col()
        .key(key)
        .w_full()
        .min_h(42.)
        .radius(10.)
        .px(10.)
        .py(6.)
        .fill(k.c.bg_base)
        .hover_fill(k.c.layer_02)
        .on_secondary_press(move |s: &mut ShellState, _, tx| editor::menu(s, &id, tx))
        .child(line)
}

fn tasks_kanban_surface(s: &ShellState, k: &Kit) -> El {
    let scoped_project = s
        .projects
        .iter()
        .find(|p| Some(&p.id) == s.kanban_project_id.as_ref());
    let scope = scoped_project.map(|p| &p.id);
    let mut columns: [Vec<El>; 4] = Default::default();
    let now = chrono::Utc::now().timestamp_millis();
    let mut linked = std::collections::HashSet::new();
    for task in model::sorted(s) {
        let thread = task.thread(s);
        if scope.is_some()
            && task
                .project_id
                .as_ref()
                .or_else(|| thread.map(|t| &t.project_id))
                != scope
        {
            continue;
        }
        if let Some(t) = thread {
            linked.insert(&t.id);
        }
        let index = if task.done() {
            3
        } else if let Some(t) = thread {
            model::column(t, now)
        } else {
            2
        };
        columns[index].push(task_row(s, k, task, true));
    }
    for t in &s.threads {
        if !t.deleted_at.is_empty()
            || !t.archived_at.is_empty()
            || !t.parent_thread_id.is_empty()
            || !t.sidechat_source_thread_id.is_empty()
            || linked.contains(&t.id)
        {
            continue;
        }
        if !scope.map_or_else(|| s.thread_in_space(t), |id| id == &t.project_id) {
            continue;
        }
        let target = t.id.clone();
        columns[model::column(t, now)].push(
            col()
                .key(format!("kanban-chat-{target}"))
                .w_full()
                .radius(8.)
                .px(10.)
                .py(8.)
                .fill(k.c.bg_base)
                .hover_fill(k.c.layer_02)
                .role("button")
                .label(format!("Open chat {}", t.title))
                .focusable(true)
                .press_on_return()
                .child(
                    text(t.title.clone())
                        .font(type_::body())
                        .color(k.c.text_base)
                        .truncate(),
                )
                .on_press_tx(move |s: &mut ShellState, tx| {
                    commands::open_thread(s, target.clone(), tx)
                }),
        );
    }
    let total: usize = columns.iter().map(Vec::len).sum();
    let mut board = row()
        .key("kanban-board")
        .grow(1.)
        .min_h(0.)
        .w_full()
        .px(16.)
        .py(16.)
        .gap(12.)
        .items_start();
    for (i, cards) in columns.into_iter().enumerate() {
        let name = ["In progress", "Awaiting you", "Draft", "Done"][i];
        let mut column = col()
            .key(format!("kanban-col-{i}"))
            .grow(1.)
            .min_w(0.)
            .shrink()
            .h_full()
            .px(8.)
            .py(8.)
            .gap(8.)
            .radius(10.)
            .fill(k.c.layer_01)
            .child(
                row()
                    .gap(6.)
                    .items_center()
                    .child(text(name).font(type_::title()).color(k.c.text_base))
                    .child(
                        text(cards.len().to_string())
                            .font(type_::body())
                            .color(k.c.text_muted),
                    ),
            );
        let mut list = col()
            .w_full()
            .min_h(0.)
            .grow(1.)
            .gap(8.)
            .scroll(rune::ScrollSpec::default());
        if cards.is_empty() {
            list = list.child(text("No tasks").font(type_::body()).color(k.c.text_muted))
        }
        for card in cards {
            list = list.child(card)
        }
        column = column.child(list);
        board = board.child(column);
    }
    let mut surface = col().key("tasks").grow(1.0).w_full().fill(k.c.bg_base);
    if let Some(project) = scoped_project {
        surface = surface.child(
            row()
                .key("kanban-project-header")
                .w_full()
                .h(44.0)
                .px(16.0)
                .gap(8.0)
                .items_center()
                .child(
                    el().key("kanban-back-to-overview")
                        .role("button")
                        .label("Back to all projects")
                        .size(24.0, 24.0)
                        .radius(6.0)
                        .center()
                        .hover_fill(k.c.layer_02)
                        .child(
                            text("‹".to_string())
                                .font(type_::title())
                                .color(k.c.text_muted),
                        )
                        .on_press(|s: &mut ShellState| {
                            s.kanban_project_id = None;
                        }),
                )
                .child(
                    el().key("kanban-project-title").shrink().min_w(0.0).child(
                        text(project.name.clone())
                            .font(type_::title())
                            .color(k.c.text_base)
                            .truncate(),
                    ),
                )
                .child(
                    text(format!("{total} tasks"))
                        .font(type_::body())
                        .color(k.c.text_muted),
                ),
        );
    }
    if let Some(e) = &s.task_editor {
        surface = surface.child(editor::panel(s, k, e))
    }
    surface.child(board).child(quick_add(s, k, false)).into()
}

fn task_circle_glyph(done: bool, k: &Kit) -> El {
    // upstream size-4.5 (18px); todo = outline circle, done = filled foreground circle
    let mut e = el()
        .size(18.0, 18.0)
        .radius(9.0)
        .border(1.5, if done { k.c.text_base } else { k.c.text_muted });
    if done {
        e = e.fill(k.c.text_base).child(
            col()
                .key("task-check")
                .grow(1.0)
                .items_center()
                .justify_center()
                .child(
                    text("\u{2713}")
                        .font(rune::TextStyle::new(10.0, 700.0))
                        .color(k.c.bg_base),
                ),
        );
    }
    e.into()
}

pub(super) fn today_count(s: &ShellState) -> usize {
    let today = chrono::Local::now().date_naive().to_string();
    s.todos
        .iter()
        .filter(|t| !t.done() && t.today(s, &today))
        .count()
}

pub(super) fn inbox(s: &ShellState, k: &Kit) -> El {
    rows(s, k, true)
}

fn rows(s: &ShellState, k: &Kit, inbox: bool) -> El {
    let today = chrono::Local::now().date_naive().to_string();
    let mut list = col().key("task-rows").gap(2.).w_full();
    if s.todos.is_empty() && s.task_load == Load::Failed {
        list = list.child(
            row()
                .items_center()
                .gap(12.)
                .child(
                    text("Couldn’t load your tasks")
                        .font(type_::body())
                        .color(k.c.text_base),
                )
                .child(
                    button("tasks-retry".into(), "Try again", "Try again", k).on_press(
                        |s: &mut ShellState| {
                            s.task_load = Load::Loading;
                            commands::send(commands::ShellCommand::FetchTodos);
                        },
                    ),
                ),
        );
    }
    let mut done = col().key("task-done-rows").gap(2.).w_full();
    let mut completed = 0;
    for task in model::sorted(s) {
        if inbox && !task.today(s, &today) {
            continue;
        }
        if task.done() {
            completed += 1;
            if !inbox && !s.tasks_show_done && completed > 2 {
                continue;
            }
        }
        let item = if let Some(e) = s.task_editor.as_ref().filter(|e| e.task.id == task.id) {
            editor::panel(s, k, e)
        } else {
            task_row(s, k, task, false)
        };
        if task.done() {
            done = done.child(item)
        } else {
            list = list.child(item)
        }
    }
    if !inbox && completed > 2 {
        let label = if s.tasks_show_done {
            "Show less".to_owned()
        } else {
            format!("Show all {completed} done")
        };
        done = done.child(
            button("task-show-done".into(), &label, &label, k)
                .on_press(|s: &mut ShellState| s.tasks_show_done = !s.tasks_show_done),
        );
    }
    list = list.child(quick_add(s, k, inbox));
    if completed > 0 {
        list = list.child(done.mt(26.));
    }
    list
}

pub(super) fn tasks_surface(s: &ShellState, k: &Kit) -> El {
    // upstream tasks: centered max-w-[36rem] column, title 2xl + dynamic summary caption,
    // open rows then quick-add below, completed section at the bottom; list/kanban toggle in chrome
    if s.tasks_view == "kanban" {
        return tasks_kanban_surface(s, k);
    }
    let caption = if s.task_load == Load::Loading {
        "Loading…".into()
    } else {
        model::summary(s)
    };
    col()
        .key("tasks")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col()
                .key("tasks-column")
                .min_h(0.0)
                .scroll(rune::ScrollSpec::default())
                .grow(1.0)
                .w_full()
                .items_center()
                .child(
                    col()
                        .key("tasks-inner")
                        .w_full()
                        .max_w(576.0)
                        .px(24.0)
                        .pt(40.0)
                        .pb(80.0)
                        .gap(28.0)
                        .child(
                            col()
                                .key("tasks-header")
                                .px(12.0)
                                .gap(4.0)
                                .child(
                                    text("Tasks")
                                        .font(
                                            rune::TextStyle::new(24.0, 600.0)
                                                .lh(32.0)
                                                .tracking(-0.6),
                                        )
                                        .color(k.c.text_base),
                                )
                                .child(text(caption).font(type_::body()).color(k.c.text_muted)),
                        )
                        .child(rows(s, k, false)),
                ),
        )
        .into()
}
