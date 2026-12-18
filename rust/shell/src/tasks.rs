use crate::{El, Kit, ShellState, col, el, row, text, type_};

pub(super) fn kanban_project_selected(s: &ShellState) -> bool {
    if s.tasks_view != "kanban" {
        return false;
    }
    let Some(project_id) = s.kanban_project_id.as_deref() else {
        return false;
    };
    s.projects.iter().any(|project| project.id == project_id)
}

fn tasks_kanban_surface(s: &ShellState, k: &Kit) -> El {
    // upstream kanban board: columns In progress / Awaiting you / Draft / Done.
    // simple non-delegated todos land in Draft (open) or Done (completed);
    // delegation-driven columns stay empty until tasks are handed to agents.
    let scoped_project = s
        .kanban_project_id
        .as_deref()
        .and_then(|project_id| s.projects.iter().find(|project| project.id == project_id));
    let scoped_project_id = scoped_project.map(|project| project.id.as_str());
    let in_scope = |project_id: &Option<String>| match scoped_project_id {
        Some(id) => project_id.as_deref() == Some(id),
        None => true,
    };
    let draft: Vec<&(String, String, bool, Option<String>)> = s
        .todos
        .iter()
        .filter(|(_, _, done, project_id)| !done && in_scope(project_id))
        .collect();
    let done: Vec<&(String, String, bool, Option<String>)> = s
        .todos
        .iter()
        .filter(|(_, _, done, project_id)| *done && in_scope(project_id))
        .collect();
    let total = draft.len() + done.len();
    let mut board = row().key("kanban-board").grow(1.0).w_full().px(16.0).py(16.0).gap(12.0).items_start();
    let columns: [(&str, Vec<&(String, String, bool, Option<String>)>); 4] = [
        ("In progress", Vec::new()),
        ("Awaiting you", Vec::new()),
        ("Draft", draft),
        ("Done", done),
    ];
    for (i, (name, cards)) in columns.iter().enumerate() {
        let mut c = col().key(format!("kanban-col-{i}"))
            .grow(1.0)
            .h_full()
            .px(8.0)
            .py(8.0)
            .gap(8.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .child(
                row().key(format!("kanban-col-{i}-header"))
                    .gap(6.0)
                    .items_center()
                    .child(text(name.to_string()).font(type_::title()).color(k.c.text_base))
                    .child(text(format!("{}", cards.len())).font(type_::body()).color(k.c.text_muted)),
            );
        if cards.is_empty() {
            c = c.child(text("No tasks".to_string()).font(type_::body()).color(k.c.text_muted));
        } else {
            for (id, title, _, _) in cards.iter() {
                c = c.child(
                    col().key(format!("kanban-card-{}", &id[..8.min(id.len())]))
                        .w_full()
                        .px(10.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(k.c.bg_base)
                        .border(1.0, k.c.border_base)
                        .child(text(title.clone()).font(type_::body()).color(k.c.text_base)),
                );
            }
        }
        board = board.child(c);
    }
    let mut surface = col().key("tasks")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base);
    if let Some(project) = scoped_project {
        surface = surface.child(
            row().key("kanban-project-header")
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
                        .child(text("‹".to_string()).font(type_::title()).color(k.c.text_muted))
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
    surface.child(board).into()
}

fn task_circle_glyph(done: bool, k: &Kit) -> El {
    // upstream size-4.5 (18px); todo = outline circle, done = filled foreground circle
    let mut e = el()
        .size(18.0, 18.0)
        .radius(9.0)
        .border(1.5, if done { k.c.text_base } else { k.c.text_muted });
    if done {
        e = e.fill(k.c.text_base).child(
            col().key("task-check").grow(1.0).items_center().justify_center().child(
                text("\u{2713}").font(rune::TextStyle::new(10.0, 700.0)).color(k.c.bg_base),
            ),
        );
    }
    e.into()
}

fn todo_rows(s: &ShellState, k: &Kit) -> El {
    // upstream: rows gap-0.5, min-h-10.5 rounded-xl px-3, then quick-add with dashed circle below
    let mut list = col().key("task-rows").gap(2.0);
    let open: Vec<&(String, String, bool, Option<String>)> = s.todos.iter().filter(|(_, _, d, _)| !d).collect();
    let done: Vec<&(String, String, bool, Option<String>)> = s.todos.iter().filter(|(_, _, d, _)| *d).collect();
    for (id, title, d, _) in open.iter() {
        let idc = id.to_string();
        let dc = *d;
        list = list.child(
            row().key(format!("todo-{}", &id[..8.min(id.len())]))
                .role("button")
                .label(format!("Complete {}", title))
                .min_h(42.0)
                .radius(12.0)
                .px(12.0)
                .gap(12.0)
                .items_center()
                .on_press(move |_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::ToggleTodo(idc.clone(), dc));
                })
                .child(task_circle_glyph(*d, k))
                .child(
                    text(title.clone())
                        .font(type_::body())
                        .color(k.c.text_base),
                ),
        );
    }
    // quick add row sits below the list upstream, with a dashed circle
    list = list.child(
        row().key("tasks-add")
            .min_h(42.0)
            .radius(12.0)
            .px(12.0)
            .gap(12.0)
            .items_center()
            .child(
                el().key("tasks-add-circle")
                    .size(18.0, 18.0)
                    .radius(9.0)
                    .border(1.5, k.c.border_base),
            )
            .child(
                rune::text_input(&s.task_input, type_::body())
                    .key("task-input")
                    .label("New task")
                    .grow(1.0)
                    .placeholder("Add a task, or press Tab to hand it to an agent", k.c.text_faint)
                    .on_edit(|s: &mut ShellState| &mut s.task_input)
                    .on_submit(|s: &mut ShellState, _tx| {
                        let t = s.task_input.text.clone();
                        if !t.trim().is_empty() {
                            s.task_input = rune::TextEdit::new("");
                            crate::commands::send(crate::commands::ShellCommand::CreateTodo(t));
                        }
                    })
                    .into(),
            ),
    );
    let mut outer = col().key("task-lists").gap(2.0).child(list);
    if !done.is_empty() {
        let mut donecol = col().key("task-done-rows").gap(2.0);
        for (id, title, d, _) in done.iter() {
            let idc = id.to_string();
            let dc = *d;
            donecol = donecol.child(
                row().key(format!("todo-done-{}", &id[..8.min(id.len())]))
                    .role("button")
                    .label(format!("Reopen {}", title))
                    .min_h(42.0)
                    .radius(12.0)
                    .px(12.0)
                    .gap(12.0)
                    .items_center()
                    .on_press(move |_s: &mut ShellState| {
                        crate::commands::send(crate::commands::ShellCommand::ToggleTodo(idc.clone(), dc));
                    })
                    .child(task_circle_glyph(true, k))
                    .child(
                        text(title.clone())
                            .font(type_::body())
                            .color(k.c.text_muted),
                    ),
            );
        }
        outer = outer.child(donecol);
    }
    outer.into()
}

pub(super) fn tasks_surface(s: &ShellState, k: &Kit) -> El {
    // upstream tasks: centered max-w-[36rem] column, title 2xl + dynamic summary caption,
    // open rows then quick-add below, completed section at the bottom; list/kanban toggle in chrome
    if s.tasks_view == "kanban" {
        return tasks_kanban_surface(s, k);
    }
    let open_count = s.todos.iter().filter(|(_, _, d, _)| !d).count();
    let caption = if s.todos.is_empty() {
        "Add anything you need to do".to_string()
    } else if open_count == 0 {
        "All done".to_string()
    } else {
        format!("{} to do", open_count)
    };
    col().key("tasks")
        .grow(1.0)
        .w_full()
        .fill(k.c.bg_base)
        .child(
            col().key("tasks-column")
                .min_h(0.0)
                .scroll(rune::ScrollSpec::default())
                .grow(1.0)
                .w_full()
                .items_center()
                .child(
                    col().key("tasks-inner")
                        .w_full()
                        .max_w(576.0)
                        .px(24.0)
                        .pt(40.0)
                        .gap(28.0)
                        .child(
                            col().key("tasks-header")
                                .px(12.0)
                                .gap(4.0)
                                .child(text("Tasks").font(rune::TextStyle::new(24.0, 600.0).lh(32.0).tracking(-0.6)).color(k.c.text_base))
                                .child(
                                    text(caption)
                                        .font(type_::body())
                                        .color(k.c.text_muted),
                                ),
                        )
                        .child(todo_rows(s, k)),
                ),
        )
        .into()
}
