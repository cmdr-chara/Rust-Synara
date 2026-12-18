use super::*;

fn state_with_project(threads: Vec<state::ThreadRow>) -> state::ShellState {
    let mut s = state::ShellState::default();
    s.projects = vec![state::ProjectRow {
        id: "project-1".into(),
        name: "Synara".into(),
        root: "/repo".into(),
        kind: "project".into(),
        ..Default::default()
    }];
    s.threads = threads;
    s
}

fn thread(id: &str, project_id: &str) -> state::ThreadRow {
    state::ThreadRow {
        id: id.into(),
        title: format!("Thread {id}"),
        project_id: project_id.into(),
        ..Default::default()
    }
}

#[test]
fn project_bulk_archive_targets_match_backend_selection_rules() {
    let mut archived = thread("thread-archived", "project-1");
    archived.archived_at = "2026-09-01T00:00:00.000Z".into();
    let mut child = thread("thread-child", "project-1");
    child.parent_thread_id = "thread-a".into();
    let mut sidechat = thread("thread-sidechat", "project-1");
    sidechat.sidechat_source_thread_id = "thread-a".into();
    let mut deleted = thread("thread-deleted", "project-1");
    deleted.deleted_at = "2026-09-01T00:00:00.000Z".into();

    let s = state_with_project(vec![
        thread("thread-a", "project-1"),
        archived,
        child,
        sidechat,
        deleted,
        thread("thread-b", "project-1"),
        thread("thread-other", "project-2"),
    ]);

    assert_eq!(
        project_bulk_archive_targets(&s, "project-1"),
        vec!["thread-a".to_string(), "thread-b".to_string()],
    );
}

#[test]
fn begin_project_bulk_archive_opens_upstream_confirmation_and_take_returns_command() {
    let mut s = state_with_project(vec![
        thread("thread-a", "project-1"),
        thread("thread-b", "project-1"),
    ]);
    s.project_menu = Some(("project-1".into(), 12.0, 24.0));

    begin_project_bulk_archive(&mut s, "project-1");

    assert!(s.project_menu.is_none());
    let confirm = s
        .archive_project_confirm
        .as_ref()
        .expect("bulk archive confirmation should open");
    assert_eq!(confirm.project_id, "project-1");
    assert_eq!(confirm.project_name, "Synara");
    assert_eq!(
        confirm.thread_ids,
        vec!["thread-a".to_string(), "thread-b".to_string()],
    );
    assert_eq!(
        crate::commands::bulk_archive_confirmation_lines(
            &confirm.project_name,
            confirm.thread_ids.len(),
        ),
        (
            "Archive 2 threads in \"Synara\"?".into(),
            "Archived threads are hidden from the sidebar but can be restored later.".into(),
        ),
    );

    let command = take_project_bulk_archive_command(&mut s)
        .expect("confirmed bulk archive should produce the backend command");
    match command {
        crate::commands::ShellCommand::ArchiveThreads(ids) => {
            assert_eq!(ids, vec!["thread-a".to_string(), "thread-b".to_string()]);
        }
        _ => panic!("expected ArchiveThreads command"),
    }
    assert!(s.archive_project_confirm.is_none());
}

#[test]
fn begin_project_bulk_archive_without_targets_shows_empty_toast_and_no_confirmation() {
    let mut archived = thread("thread-archived", "project-1");
    archived.archived_at = "2026-09-01T00:00:00.000Z".into();
    let mut s = state_with_project(vec![archived]);
    s.project_menu = Some(("project-1".into(), 0.0, 0.0));

    begin_project_bulk_archive(&mut s, "project-1");

    assert!(s.project_menu.is_none());
    assert!(s.archive_project_confirm.is_none());
    assert_eq!(s.toasts.len(), 1);
    assert_eq!(s.toasts[0].title, "Nothing to archive");
    assert_eq!(s.toasts[0].body, "\"Synara\" has no threads to archive.");
}

#[test]
fn cancel_project_bulk_archive_closes_only_the_confirmation() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    begin_project_bulk_archive(&mut s, "project-1");
    cancel_project_bulk_archive(&mut s);
    assert!(s.archive_project_confirm.is_none());
    assert_eq!(s.threads.len(), 1);
}

#[test]
fn project_menu_opens_confirmation_and_confirmation_renders() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(rt.presented("project-menu").is_some());
    assert!(rt.presented("project-menu-open-in-finder").is_some());
    assert!(rt.presented("project-menu-copy-path").is_some());
    assert!(rt.presented("project-menu-sep-pin").is_some());
    assert!(rt.presented("project-menu-toggle-pin").is_some());
    assert!(rt.presented("project-menu-sep-threads").is_some());
    assert!(rt.presented("project-menu-archive-threads").is_some());

    let (x, y) = rt
        .find("project-menu-archive-threads")
        .expect("archive threads item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_none());
    assert!(rt.state.archive_project_confirm.is_some());

    rt.frame(0.048);
    assert!(rt.presented("archive-project-confirm").is_some());
    assert!(rt.presented("archive-project-confirm-cancel").is_some());
    assert!(rt.presented("archive-project-confirm-submit").is_some());
}

#[test]
fn project_menu_keeps_path_actions_without_archivable_threads() {
    let mut archived = thread("thread-archived", "project-1");
    archived.archived_at = "2026-09-01T00:00:00.000Z".into();
    let mut s = state_with_project(vec![archived]);
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(rt.presented("project-menu").is_some());
    assert!(rt.presented("project-menu-open-in-finder").is_some());
    assert!(rt.presented("project-menu-copy-path").is_some());
    assert!(rt.presented("project-menu-sep-pin").is_some());
    assert!(rt.presented("project-menu-toggle-pin").is_some());
    assert!(rt.presented("project-menu-sep-threads").is_none());
    assert!(rt.presented("project-menu-archive-threads").is_none());
}

#[test]
fn project_menu_open_in_kanban_scopes_board_to_project_and_back_returns_to_overview() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.projects.push(state::ProjectRow {
        id: "project-2".into(),
        name: "Other".into(),
        root: "/other".into(),
        kind: "project".into(),
        ..Default::default()
    });
    s.todos = vec![
        crate::tasks::Todo { id: "alpha0001".into(), title: "Alpha task".into(), project_id: Some("project-1".into()), ..Default::default() },
        crate::tasks::Todo { id: "beta0002".into(), title: "Beta task".into(), completed_at: Some("2026-01-01".into()), project_id: Some("project-2".into()), ..Default::default() },
        crate::tasks::Todo { id: "gamma0003".into(), title: "Unscoped".into(), ..Default::default() },
    ];
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(rt.presented("project-menu-open-in-kanban").is_some());

    let (x, y) = rt
        .find("project-menu-open-in-kanban")
        .expect("open in kanban item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_none());
    assert!(!rt.state.project_menu_space_open);
    assert_eq!(rt.state.surface, "tasks");
    assert_eq!(rt.state.tasks_view, "kanban");
    assert_eq!(rt.state.kanban_project_id.as_deref(), Some("project-1"));
    assert!(rt.presented("kanban-project-header").is_some());
    assert!(rt.presented("kanban-back-to-overview").is_some());
    assert!(rt.presented("kanban-card-alpha000").is_some());
    assert!(rt.presented("kanban-card-beta0002").is_none());
    assert!(rt.presented("kanban-card-gamma000").is_none());
    assert!(rt.presented("tasks-view-toggle").is_none());

    let (x, y) = rt
        .find("kanban-back-to-overview")
        .expect("back to overview position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.048);
    assert!(rt.state.kanban_project_id.is_none());
    for _ in 0..20 {
        rt.frame(0.016);
    }
    assert!(rt.presented("kanban-project-header").is_none());
    assert!(rt.presented("kanban-card-alpha000").is_some());
    assert!(rt.presented("kanban-card-beta0002").is_some());
    assert!(rt.presented("kanban-card-gamma000").is_some());
    assert!(rt.presented("tasks-view-toggle").is_some());
}

#[test]
fn apply_snapshot_reads_project_pinned_state() {
    let mut s = state::ShellState::default();
    state::apply_snapshot(
        &mut s,
        &serde_json::json!({
            "projects": [
                {"id": "project-1", "title": "Synara", "workspaceRoot": "/repo", "isPinned": true},
            ],
        }),
    );
    assert_eq!(s.projects.len(), 1);
    assert!(s.projects[0].pinned);
}

#[test]
fn project_menu_toggle_pin_unpins_pinned_project() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.projects[0].pinned = true;
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt
        .find("project-menu-toggle-pin")
        .expect("toggle pin item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);

    assert!(!rt.state.projects[0].pinned);
    assert!(rt.state.project_menu.is_none());
}

#[test]
fn project_menu_toggle_pin_pins_unpinned_project() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt
        .find("project-menu-toggle-pin")
        .expect("toggle pin item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);

    assert!(rt.state.projects[0].pinned);
    assert!(rt.state.project_menu.is_none());
}

#[test]
fn project_menu_copy_path_copies_workspace_root_and_toasts() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    let board = rune::clipboard::memory();
    rt.use_clipboard(&board);
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt
        .find("project-menu-copy-path")
        .expect("copy path item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);

    assert_eq!(board.text().map(|text| text.to_string()), Some("/repo".into()));
    assert!(rt.state.project_menu.is_none());
    assert_eq!(rt.state.toasts.len(), 1);
    assert_eq!(rt.state.toasts[0].title, "Path copied");
    assert_eq!(rt.state.toasts[0].body, "/repo");
}

#[test]
fn project_menu_open_in_finder_reveals_workspace_root() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt
        .find("project-menu-open-in-finder")
        .expect("open in finder item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);

    assert!(rt.state.project_menu.is_none());
    assert_eq!(
        rt.take_path_requests(),
        vec![rune::PathRequest {
            path: std::path::PathBuf::from("/repo"),
            action: rune::PathAction::Reveal,
        }],
    );
}

#[test]
fn project_menu_open_in_finder_without_root_shows_error_toast() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.projects[0].root.clear();
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt
        .find("project-menu-open-in-finder")
        .expect("open in finder item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);

    assert!(rt.state.project_menu.is_none());
    assert_eq!(rt.state.toasts.len(), 1);
    assert_eq!(rt.state.toasts[0].title, "Unable to open in Finder");
    assert_eq!(
        rt.state.toasts[0].body,
        "An unknown error occurred opening the folder.",
    );
}

#[test]
fn apply_snapshot_reads_project_space_id() {
    let mut s = state::ShellState::default();
    state::apply_snapshot(
        &mut s,
        &serde_json::json!({
            "projects": [
                {"id": "project-1", "title": "Synara", "workspaceRoot": "/repo", "spaceId": "space-1"},
            ],
        }),
    );
    assert_eq!(s.projects[0].space_id.as_deref(), Some("space-1"));
}

#[test]
fn project_menu_move_to_space_moves_project_and_closes_menu() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.spaces.push(("space-1".into(), "Work".into()));
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(rt.presented("project-menu-sep-space").is_some());
    assert!(rt.presented("project-menu-move-to-space").is_some());
    assert!(rt.presented("project-menu-sep-pin").is_some());
    assert!(rt.presented("project-menu-space-submenu").is_none());

    let (x, y) = rt
        .find("project-menu-move-to-space")
        .expect("move to space item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_some());
    assert!(rt.state.project_menu_space_open);
    assert!(rt.presented("project-menu-space-submenu").is_some());
    assert!(rt.presented("project-menu-space-void").is_some());
    assert!(rt.presented("project-menu-space-id-space-1").is_some());
    assert!(rt.presented("project-menu-space-sep").is_some());
    assert!(rt.presented("project-menu-new-space").is_some());

    let (x, y) = rt
        .find("project-menu-space-id-space-1")
        .expect("space destination position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.048);
    assert_eq!(rt.state.projects[0].space_id.as_deref(), Some("space-1"));
    assert!(rt.state.project_menu.is_none());
    assert!(!rt.state.project_menu_space_open);
}

#[test]
fn project_menu_move_to_space_void_option_clears_space() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.projects[0].space_id = Some("space-1".into());
    s.spaces.push(("space-1".into(), "Work".into()));
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    s.project_menu_space_open = true;
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    let (x, y) = rt
        .find("project-menu-space-void")
        .expect("void destination position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert_eq!(rt.state.projects[0].space_id, None);
    assert!(rt.state.project_menu.is_none());
    assert!(!rt.state.project_menu_space_open);
}

#[test]
fn project_menu_new_space_opens_creator_and_renders_dialog() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    s.project_menu_space_open = true;
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt
        .find("project-menu-new-space")
        .expect("new space item position");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_none());
    assert_eq!(rt.state.space_creator_project.as_deref(), Some("project-1"));
    assert!(rt.presented("space-creator-card").is_some());
    assert!(rt.presented("space-creator-input").is_some());
    assert!(rt.presented("space-creator-cancel").is_some());
    assert!(rt.presented("space-creator-create").is_some());
}

#[test]
fn space_creator_validates_name_and_moves_project() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.spaces.push(("space-1".into(), "Work".into()));
    open_space_creator_for_project(&mut s, "project-1");

    s.space_creator_input = rune::TextEdit::new("   ");
    submit_space_creator(&mut s);
    assert_eq!(s.space_creator_error, "Enter a name.");
    assert_eq!(s.space_creator_project.as_deref(), Some("project-1"));

    s.space_creator_input = rune::TextEdit::new("work");
    submit_space_creator(&mut s);
    assert_eq!(s.space_creator_error, "That name is already taken.");
    assert_eq!(s.space_creator_project.as_deref(), Some("project-1"));

    s.space_creator_input = rune::TextEdit::new("Void");
    submit_space_creator(&mut s);
    assert_eq!(s.space_creator_error, "That name is already taken.");

    s.space_creator_input = rune::TextEdit::new("Personal");
    submit_space_creator(&mut s);
    assert!(s.space_creator_project.is_none());
    assert_eq!(s.spaces.len(), 2);
    assert_eq!(s.spaces[1].1, "Personal");
    assert!(!s.spaces[1].0.is_empty());
    assert_eq!(s.projects[0].space_id.as_deref(), Some(s.spaces[1].0.as_str()));
}

#[test]
fn project_menu_dev_rows_follow_upstream_order_and_open_run_dialog() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.projects[0].scripts = vec![state::ProjectScriptRow {
        id: "dev".into(),
        name: "Dev".into(),
        command: "bun dev".into(),
        icon: "play".into(),
        run_on_worktree_create: false,
    }];
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(rt.presented("project-menu-start-dev").is_some());
    assert!(rt.presented("project-menu-stop-dev").is_none());
    assert!(rt.presented("project-menu-open-dev-server").is_none());

    let (_, copy_y) = rt.find("project-menu-copy-path").expect("copy path");
    let (_, sep_y) = rt.find("project-menu-sep-space").expect("separator");
    let (_, start_y) = rt.find("project-menu-start-dev").expect("start dev");
    let (_, move_y) = rt.find("project-menu-move-to-space").expect("move to space");
    assert!(copy_y < sep_y);
    assert!(sep_y < start_y);
    assert!(start_y < move_y);

    let (x, y) = rt.find("project-menu-start-dev").expect("start dev");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_none());
    assert_eq!(rt.state.project_run_dialog_project.as_deref(), Some("project-1"));
    assert_eq!(rt.state.project_run_dialog_input.text.trim(), "bun dev");
    assert!(rt.presented("project-run-dialog").is_some());
    assert!(rt.presented("project-run-dialog-input").is_some());
    assert!(rt.presented("project-run-dialog-run").is_some());

    let (x, y) = rt.find("project-run-dialog-run").expect("run button");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.048);
    assert!(rt.state.project_run_dialog_project.is_none());
    assert_eq!(rt.state.dev_servers.len(), 1);
    assert_eq!(rt.state.dev_servers[0].project_id, "project-1");
    assert_eq!(rt.state.dev_servers[0].command, "bun dev");
    assert_eq!(rt.state.dev_servers[0].status, "starting");
}

#[test]
fn project_menu_running_dev_server_shows_stop_and_open_dev_server() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.dev_servers.push(state::DevServerRow {
        project_id: "project-1".into(),
        command: "bun dev".into(),
        cwd: "/repo".into(),
        pid: 700,
        started_at: String::new(),
        status: "running".into(),
    });
    s.local_servers.push(state::LocalServerRow {
        id: "701:4173".into(),
        pid: 701,
        ppid: Some(700),
        command: "node".into(),
        display_name: "Vite".into(),
        cwd: Some("/outside".into()),
        ports: vec![4173],
        addresses: vec![state::LocalServerAddressRow {
            host: "127.0.0.1".into(),
            port: 4173,
            family: "tcp4".into(),
            url: Some("http://localhost:4173".into()),
        }],
    });
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);
    assert!(rt.presented("project-menu-stop-dev").is_some());
    assert!(rt.presented("project-menu-start-dev").is_none());
    assert!(rt.presented("project-menu-open-dev-server").is_some());

    let (_, stop_y) = rt.find("project-menu-stop-dev").expect("stop dev");
    let (_, open_y) = rt.find("project-menu-open-dev-server").expect("open dev");
    let (_, move_y) = rt.find("project-menu-move-to-space").expect("move to space");
    assert!(stop_y < open_y);
    assert!(open_y < move_y);

    let (x, y) = rt.find("project-menu-open-dev-server").expect("open dev server");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_none());
    assert_eq!(rt.take_url_requests(), vec!["http://localhost:4173".to_string()]);
}

#[test]
fn project_menu_stop_dev_removes_run_and_closes_menu() {
    let mut s = state_with_project(vec![thread("thread-a", "project-1")]);
    s.dev_servers.push(state::DevServerRow {
        project_id: "project-1".into(),
        command: "bun dev".into(),
        cwd: "/repo".into(),
        pid: 700,
        started_at: String::new(),
        status: "running".into(),
    });
    s.tour_step = -1;
    s.onboarding_step = -1;
    s.project_menu = Some(("project-1".into(), 24.0, 24.0));
    let mut rt = rune::Runtime::new(s, crate::view, (1200.0, 800.0), rune::Env::new(true, 1.0));
    rt.frame(0.0);
    rt.frame(0.016);

    let (x, y) = rt.find("project-menu-stop-dev").expect("stop dev");
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.032);
    assert!(rt.state.project_menu.is_none());
    assert!(rt.state.dev_servers.is_empty());
}

#[test]
fn project_menu_local_server_attribution_prefers_tracked_pid_then_deepest_cwd() {
    let mut s = state::ShellState::default();
    s.projects = vec![
        state::ProjectRow {
            id: "root".into(),
            root: "/repo".into(),
            kind: "project".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "web".into(),
            root: "/repo/apps/web".into(),
            kind: "project".into(),
            ..Default::default()
        },
    ];
    s.dev_servers.push(state::DevServerRow {
        project_id: "root".into(),
        cwd: "/repo".into(),
        pid: 700,
        ..Default::default()
    });
    s.local_servers = vec![
        state::LocalServerRow {
            id: "tracked".into(),
            pid: 701,
            ppid: Some(700),
            cwd: Some("/outside".into()),
            addresses: vec![state::LocalServerAddressRow {
                host: "127.0.0.1".into(),
                port: 4173,
                family: "tcp4".into(),
                url: Some("http://localhost:4173".into()),
            }],
            ..Default::default()
        },
        state::LocalServerRow {
            id: "fallback".into(),
            pid: 800,
            ppid: Some(1),
            cwd: Some("/repo/apps/web/src".into()),
            addresses: vec![state::LocalServerAddressRow {
                host: "127.0.0.1".into(),
                port: 4174,
                family: "tcp4".into(),
                url: Some("http://localhost:4174".into()),
            }],
            ..Default::default()
        },
    ];
    assert_eq!(
        project_menu_local_server(&s, "root").map(|server| server.id.as_str()),
        Some("tracked")
    );
    assert_eq!(
        project_menu_local_server(&s, "web").map(|server| server.id.as_str()),
        Some("fallback")
    );
}

#[test]
fn snapshot_and_dev_server_events_update_menu_state() {
    let mut s = state::ShellState::default();
    state::apply_snapshot(
        &mut s,
        &serde_json::json!({
            "projects": [{
                "id": "project-1",
                "title": "Synara",
                "workspaceRoot": "/repo",
                "scripts": [{
                    "id": "dev",
                    "name": "Dev",
                    "command": "bun dev",
                    "icon": "play",
                    "runOnWorktreeCreate": false,
                }],
            }],
        }),
    );
    assert_eq!(s.projects[0].scripts.len(), 1);
    assert_eq!(s.projects[0].scripts[0].command, "bun dev");

    state::apply_dev_server_event(
        &mut s,
        &serde_json::json!({
            "type": "snapshot",
            "servers": [{
                "projectId": "project-1",
                "command": "bun dev",
                "cwd": "/repo",
                "pid": 42,
                "startedAt": "2026-12-16T00:00:00.000Z",
                "status": "starting",
            }],
        }),
    );
    assert_eq!(s.dev_servers.len(), 1);
    assert_eq!(s.dev_servers[0].pid, 42);

    state::apply_dev_server_event(
        &mut s,
        &serde_json::json!({
            "type": "upserted",
            "server": {
                "projectId": "project-1",
                "command": "bun dev",
                "cwd": "/repo",
                "pid": 42,
                "startedAt": "2026-12-16T00:00:00.000Z",
                "status": "running",
            },
        }),
    );
    assert_eq!(s.dev_servers.len(), 1);
    assert_eq!(s.dev_servers[0].status, "running");

    state::apply_local_servers_snapshot(
        &mut s,
        &serde_json::json!({
            "servers": [{
                "id": "42:5173",
                "pid": 42,
                "command": "node",
                "displayName": "Vite",
                "cwd": "/repo",
                "ports": [5173],
                "addresses": [{
                    "host": "*",
                    "port": 5173,
                    "family": "tcp4",
                    "url": null,
                }],
            }],
        }),
    );
    assert_eq!(s.local_servers.len(), 1);
    assert_eq!(
        local_server_first_url(&s.local_servers[0]).as_deref(),
        Some("http://localhost:5173")
    );
    assert_eq!(
        project_menu_local_server(&s, "project-1").map(|server| server.id.as_str()),
        Some("42:5173")
    );

    state::apply_dev_server_event(
        &mut s,
        &serde_json::json!({
            "type": "removed",
            "projectId": "project-1",
            "reason": "exited",
        }),
    );
    assert!(s.dev_servers.is_empty());
}

#[test]
fn project_run_command_scripts_follow_upstream_upsert_rules() {
    let existing = vec![state::ProjectScriptRow {
        id: "dev".into(),
        name: "Dev".into(),
        command: "bun dev".into(),
        icon: "play".into(),
        run_on_worktree_create: false,
    }];
    assert!(upsert_project_run_command_scripts(&existing, " bun dev ").is_none());
    let updated =
        upsert_project_run_command_scripts(&existing, " bun custom ").expect("updated");
    assert_eq!(updated[0].command, "bun custom");

    let added = upsert_project_run_command_scripts(&[], "bun custom").expect("added");
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].id, "dev");
    assert_eq!(added[0].name, "dev");
    assert_eq!(added[0].icon, "play");
    assert!(!added[0].run_on_worktree_create);

    let setup = vec![state::ProjectScriptRow {
        id: "dev".into(),
        name: "Setup".into(),
        command: "bun install".into(),
        icon: "configure".into(),
        run_on_worktree_create: true,
    }];
    let added_after_setup =
        upsert_project_run_command_scripts(&setup, "bun dev").expect("added");
    assert_eq!(added_after_setup.len(), 2);
    assert_eq!(added_after_setup[1].id, "dev-2");
    assert_eq!(added_after_setup[1].name, "dev");
}

#[test]
fn project_run_runnable_projects_exclude_home_chat_container_rows() {
    let mut s = state::ShellState::default();
    s.home_dir = "/Users/demo".into();
    s.chat_workspace_root = "/Users/demo/Documents/Synara".into();
    s.projects = vec![
        state::ProjectRow {
            id: "app".into(),
            name: "App".into(),
            root: "/Users/demo/Developer/app".into(),
            kind: "project".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "chat-thread".into(),
            name: "Chat".into(),
            root: "/Users/demo/Documents/Synara/thread-1".into(),
            kind: "chat".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "chat-root".into(),
            name: "Chats".into(),
            root: "/Users/demo/Documents/Synara".into(),
            kind: "chat".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "home".into(),
            name: "Home".into(),
            root: "/Users/demo".into(),
            kind: "project".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "legacy-remote".into(),
            name: "Other".into(),
            remote_name: "Home".into(),
            root: "/Users/demo".into(),
            kind: "project".into(),
            ..Default::default()
        },
    ];
    let runnable = project_run_runnable_projects(&s);
    let ids: Vec<&str> = runnable.iter().map(|project| project.id.as_str()).collect();
    assert_eq!(ids, vec!["app"]);

    let mut unresolved = state::ShellState::default();
    unresolved.projects = vec![
        state::ProjectRow {
            id: "chat".into(),
            name: "Chat".into(),
            root: "/anywhere".into(),
            kind: "chat".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "home".into(),
            name: "Home".into(),
            root: "/home".into(),
            kind: "project".into(),
            ..Default::default()
        },
    ];
    let runnable = project_run_runnable_projects(&unresolved);
    let ids: Vec<&str> = runnable.iter().map(|project| project.id.as_str()).collect();
    assert_eq!(ids, vec!["home"]);
}

#[test]
fn local_server_attribution_ignores_home_chat_container_projects() {
    let mut s = state::ShellState::default();
    s.home_dir = "/Users/demo".into();
    s.chat_workspace_root = "/Users/demo/Documents/Synara".into();
    s.projects.push(state::ProjectRow {
        id: "chat".into(),
        name: "Chat".into(),
        root: "/Users/demo/Documents/Synara/thread-1".into(),
        kind: "chat".into(),
        ..Default::default()
    });
    s.local_servers.push(state::LocalServerRow {
        id: "server".into(),
        cwd: Some("/Users/demo/Documents/Synara/thread-1".into()),
        ..Default::default()
    });
    assert!(project_menu_local_server(&s, "chat").is_none());
}

#[test]
fn select_primary_project_run_command_prefers_saved_then_dev_start_target_cwd() {
    let saved_project = state::ProjectRow {
        id: "saved".into(),
        root: "/repo".into(),
        kind: "project".into(),
        scripts: vec![state::ProjectScriptRow {
            id: "dev".into(),
            name: "Dev".into(),
            command: "bun saved".into(),
            icon: "play".into(),
            run_on_worktree_create: false,
        }],
        ..Default::default()
    };
    let discovered = vec![
        state::ProjectDiscoveredTargetRow {
            cwd: "/repo/packages/api".into(),
            relative_path: "packages/api".into(),
            package_name: "api".into(),
            scripts: vec![state::ProjectDiscoveredScriptRow {
                name: "start".into(),
                command: "bun start".into(),
            }],
        },
        state::ProjectDiscoveredTargetRow {
            cwd: "/repo/apps/web".into(),
            relative_path: "apps/web".into(),
            package_name: "web".into(),
            scripts: vec![state::ProjectDiscoveredScriptRow {
                name: "dev".into(),
                command: "bun dev".into(),
            }],
        },
    ];
    let selected =
        state::select_primary_project_run_command(&saved_project, &discovered).expect("saved");
    assert_eq!(selected.source, "saved");
    assert_eq!(selected.command, "bun saved");
    assert_eq!(selected.cwd, "/repo");

    let mut discovered_only = saved_project.clone();
    discovered_only.scripts = vec![state::ProjectScriptRow {
        id: "setup".into(),
        name: "Setup".into(),
        command: "bun install".into(),
        icon: "configure".into(),
        run_on_worktree_create: true,
    }];
    let selected = state::select_primary_project_run_command(&discovered_only, &discovered)
        .expect("discovered dev");
    assert_eq!(selected.source, "discovered");
    assert_eq!(selected.command, "bun dev");
    assert_eq!(selected.cwd, "/repo/apps/web");

    let start_only = vec![discovered[0].clone()];
    let selected =
        state::select_primary_project_run_command(&discovered_only, &start_only).expect("start");
    assert_eq!(selected.command, "bun start");
    assert_eq!(selected.cwd, "/repo/packages/api");

    assert!(state::select_primary_project_run_command(&discovered_only, &[]).is_none());
}

#[test]
fn parse_project_discovered_targets_keeps_trimmed_contract_fields() {
    let targets = state::parse_project_discovered_targets(&serde_json::json!({
        "targets": [
            {
                "cwd": " /repo/apps/web ",
                "relativePath": "apps/web",
                "packageName": " web ",
                "scripts": [
                    {"name": " dev ", "command": " bun dev "},
                    {"name": "", "command": "skipped"},
                    {"name": "start", "command": "   "}
                ]
            },
            {"cwd": "   ", "scripts": []}
        ]
    }));
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].cwd, "/repo/apps/web");
    assert_eq!(targets[0].relative_path, "apps/web");
    assert_eq!(targets[0].package_name, "web");
    assert_eq!(
        targets[0].scripts,
        vec![state::ProjectDiscoveredScriptRow {
            name: "dev".into(),
            command: "bun dev".into(),
        }]
    );
}

#[test]
fn background_discovery_requests_runnable_projects_once_and_prefills_run_dialog() {
    let mut s = state::ShellState::default();
    s.home_dir = "/Users/demo".into();
    s.chat_workspace_root = "/Users/demo/Documents/Synara".into();
    s.project_run_discovery_enabled = true;
    s.projects = vec![
        state::ProjectRow {
            id: "app".into(),
            name: "App".into(),
            root: "/repo/app".into(),
            kind: "project".into(),
            ..Default::default()
        },
        state::ProjectRow {
            id: "saved".into(),
            name: "Saved".into(),
            root: "/repo/saved".into(),
            kind: "project".into(),
            scripts: vec![state::ProjectScriptRow {
                id: "dev".into(),
                name: "Dev".into(),
                command: "bun saved".into(),
                icon: "play".into(),
                run_on_worktree_create: false,
            }],
            ..Default::default()
        },
        state::ProjectRow {
            id: "setup".into(),
            name: "Setup".into(),
            root: "/repo/setup".into(),
            kind: "project".into(),
            scripts: vec![state::ProjectScriptRow {
                id: "setup".into(),
                name: "Setup".into(),
                command: "bun install".into(),
                icon: "configure".into(),
                run_on_worktree_create: true,
            }],
            ..Default::default()
        },
        state::ProjectRow {
            id: "chat".into(),
            name: "Chat".into(),
            root: "/Users/demo/Documents/Synara/thread-1".into(),
            kind: "chat".into(),
            ..Default::default()
        },
    ];

    assert_eq!(
        project_run_discovery_poll(&mut s),
        vec!["/repo/app".to_string(), "/repo/setup".to_string()]
    );
    assert!(project_run_discovery_poll(&mut s).is_empty());

    let web_target = state::ProjectDiscoveredTargetRow {
        cwd: "/repo/apps/web".into(),
        relative_path: "apps/web".into(),
        package_name: "web".into(),
        scripts: vec![state::ProjectDiscoveredScriptRow {
            name: "dev".into(),
            command: "bun web".into(),
        }],
    };
    let api_target = state::ProjectDiscoveredTargetRow {
        cwd: "/repo/packages/api".into(),
        relative_path: "packages/api".into(),
        package_name: "api".into(),
        scripts: vec![state::ProjectDiscoveredScriptRow {
            name: "start".into(),
            command: "bun start".into(),
        }],
    };
    state::apply_project_discovered_targets(
        &mut s,
        "app",
        vec![api_target.clone(), web_target.clone()],
    );
    s.projects[0].root = "/repo/app-renamed".into();
    assert_eq!(
        project_run_discovery_poll(&mut s),
        vec!["/repo/app-renamed".to_string()]
    );
    assert!(!s.project_discovered_targets.contains_key("app"));

    state::apply_project_discovered_targets(
        &mut s,
        "app",
        vec![api_target.clone(), web_target.clone()],
    );
    open_project_run_dialog(&mut s, "app");
    assert_eq!(s.project_run_dialog_project.as_deref(), Some("app"));
    assert_eq!(s.project_run_dialog_input.text.trim(), "bun web");
    assert_eq!(s.project_run_dialog_cwd, "/repo/apps/web");

    open_project_run_dialog(&mut s, "saved");
    assert_eq!(s.project_run_dialog_input.text.trim(), "bun saved");
    assert_eq!(s.project_run_dialog_cwd, "/repo/saved");

    close_project_run_dialog(&mut s);
    s.project_discovered_targets.remove("app");
    s.project_run_dialog_project = Some("app".into());
    s.project_run_dialog_input = rune::TextEdit::default();
    s.project_run_dialog_cwd = "/repo/app-renamed".into();
    state::apply_project_discovered_targets(&mut s, "app", vec![web_target]);
    assert_eq!(s.project_run_dialog_input.text.trim(), "bun web");
    assert_eq!(s.project_run_dialog_cwd, "/repo/apps/web");
}

#[test]
fn project_run_discovery_activation_waits_500ms_after_thread_hydration() {
    let mut s = state::ShellState::default();
    s.projects = vec![state::ProjectRow {
        id: "app".into(),
        name: "App".into(),
        root: "/repo/app".into(),
        kind: "project".into(),
        ..Default::default()
    }];
    assert_eq!(project_run_discovery_activation_step(&mut s, 5.0), (false, None));
    assert_eq!(s.project_run_discovery_activation_due_clock, 0.0);
    assert!(project_run_discovery_poll(&mut s).is_empty());

    s.threads_hydrated = true;
    let (changed, wake) = project_run_discovery_activation_step(&mut s, 5.0);
    assert!(!changed);
    assert_eq!(wake, Some(std::time::Duration::from_millis(500)));
    assert_eq!(s.project_run_discovery_activation_due_clock, 5.5);
    let (changed, wake) = project_run_discovery_activation_step(&mut s, 5.25);
    assert!(!changed);
    assert_eq!(wake, Some(std::time::Duration::from_millis(250)));
    assert!(!s.project_run_discovery_enabled);
    assert!(project_run_discovery_poll(&mut s).is_empty());

    let (changed, wake) = project_run_discovery_activation_step(&mut s, 5.5);
    assert!(changed);
    assert_eq!(wake, None);
    assert!(s.project_run_discovery_enabled);
    assert_eq!(
        project_run_discovery_poll(&mut s),
        vec!["/repo/app".to_string()]
    );

    let mut snapshot_state = state::ShellState::default();
    state::apply_snapshot(&mut snapshot_state, &serde_json::json!({ "threads": [] }));
    assert!(snapshot_state.threads_hydrated);
}

#[test]
fn project_run_discovery_reuses_per_cwd_cache_and_refetches_stale_on_new_mount() {
    fn project(id: &str, root: &str) -> state::ProjectRow {
        state::ProjectRow {
            id: id.into(),
            name: id.into(),
            root: root.into(),
            kind: "project".into(),
            ..Default::default()
        }
    }
    fn target(command: &str) -> state::ProjectDiscoveredTargetRow {
        state::ProjectDiscoveredTargetRow {
            cwd: "/repo/app".into(),
            relative_path: String::new(),
            package_name: "app".into(),
            scripts: vec![state::ProjectDiscoveredScriptRow {
                name: "dev".into(),
                command: command.into(),
            }],
        }
    }

    let mut s = state::ShellState::default();
    s.project_run_discovery_enabled = true;
    s.projects = vec![project("app", "/repo/app"), project("twin", "/repo/app")];
    let t0 = std::time::Instant::now();
    let (requests, wake) = project_run_discovery_poll_at(&mut s, t0);
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert_eq!(wake, None);
    assert_eq!(
        s.project_discovery_cache
            .get("/repo/app")
            .map(|entry| entry.in_flight),
        Some(true)
    );

    let targets = vec![target("bun dev")];
    state::record_project_discovery_success(&mut s, "/repo/app", targets.clone(), t0);
    assert_eq!(s.project_discovered_targets.get("app"), Some(&targets));
    assert_eq!(s.project_discovered_targets.get("twin"), Some(&targets));
    assert!(project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(10))
        .0
        .is_empty());

    s.projects.push(project("fresh", "/repo/app"));
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(20));
    assert!(requests.is_empty());
    assert_eq!(s.project_discovered_targets.get("fresh"), Some(&targets));

    let stale_at = t0 + std::time::Duration::from_secs(31);
    assert!(project_run_discovery_poll_at(&mut s, stale_at).0.is_empty());
    s.projects.push(project("stale", "/repo/app"));
    let (requests, _) = project_run_discovery_poll_at(&mut s, stale_at);
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert_eq!(s.project_discovered_targets.get("stale"), Some(&targets));

    let refreshed = vec![target("bun web")];
    state::record_project_discovery_success(&mut s, "/repo/app", refreshed.clone(), stale_at);
    assert!(!state::invalidate_stale_project_discovery_on_focus(
        &mut s,
        stale_at + std::time::Duration::from_secs(10)
    ));
    assert!(state::invalidate_stale_project_discovery_on_focus(
        &mut s,
        stale_at + std::time::Duration::from_secs(31)
    ));
    let refresh_at = stale_at + std::time::Duration::from_secs(31);
    let (requests, _) = project_run_discovery_poll_at(&mut s, refresh_at);
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    state::record_project_discovery_failure(&mut s, "/repo/app", refresh_at);
    assert_eq!(s.project_discovered_targets.get("app"), Some(&refreshed));
}

#[test]
fn project_run_discovery_retries_failures_with_exponential_backoff_then_stops() {
    let mut s = state::ShellState::default();
    s.project_run_discovery_enabled = true;
    s.projects = vec![state::ProjectRow {
        id: "app".into(),
        name: "App".into(),
        root: "/repo/app".into(),
        kind: "project".into(),
        ..Default::default()
    }];
    let t0 = std::time::Instant::now();
    assert_eq!(
        project_run_discovery_poll_at(&mut s, t0).0,
        vec!["/repo/app".to_string()]
    );
    state::record_project_discovery_failure(&mut s, "/repo/app", t0);
    assert_eq!(s.project_discovery_cache["/repo/app"].failures, 1);
    assert_eq!(
        s.project_discovery_cache["/repo/app"].next_retry_at,
        Some(t0 + std::time::Duration::from_secs(1))
    );
    let (requests, wake) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_millis(500));
    assert!(requests.is_empty());
    assert_eq!(wake, Some(std::time::Duration::from_millis(500)));

    let retry1 = t0 + std::time::Duration::from_secs(1);
    assert_eq!(
        project_run_discovery_poll_at(&mut s, retry1).0,
        vec!["/repo/app".to_string()]
    );
    state::record_project_discovery_failure(&mut s, "/repo/app", retry1);
    assert_eq!(s.project_discovery_cache["/repo/app"].failures, 2);
    assert_eq!(
        s.project_discovery_cache["/repo/app"].next_retry_at,
        Some(t0 + std::time::Duration::from_secs(3))
    );
    let (requests, wake) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(2));
    assert!(requests.is_empty());
    assert_eq!(wake, Some(std::time::Duration::from_secs(1)));

    let retry2 = t0 + std::time::Duration::from_secs(3);
    assert_eq!(
        project_run_discovery_poll_at(&mut s, retry2).0,
        vec!["/repo/app".to_string()]
    );
    state::record_project_discovery_failure(&mut s, "/repo/app", retry2);
    assert_eq!(s.project_discovery_cache["/repo/app"].failures, 3);
    assert_eq!(
        s.project_discovery_cache["/repo/app"].next_retry_at,
        Some(t0 + std::time::Duration::from_secs(7))
    );

    let retry3 = t0 + std::time::Duration::from_secs(7);
    assert_eq!(
        project_run_discovery_poll_at(&mut s, retry3).0,
        vec!["/repo/app".to_string()]
    );
    state::record_project_discovery_failure(&mut s, "/repo/app", retry3);
    assert_eq!(s.project_discovery_cache["/repo/app"].failures, 4);
    assert_eq!(s.project_discovery_cache["/repo/app"].next_retry_at, None);
    let (requests, wake) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(8));
    assert!(requests.is_empty());
    assert_eq!(wake, None);

    s.projects.push(state::ProjectRow {
        id: "twin".into(),
        name: "Twin".into(),
        root: "/repo/app".into(),
        kind: "project".into(),
        ..Default::default()
    });
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(9));
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert_eq!(s.project_discovery_cache["/repo/app"].failures, 0);
}

fn discovery_project(id: &str, root: &str) -> state::ProjectRow {
    state::ProjectRow {
        id: id.into(),
        name: id.into(),
        root: root.into(),
        kind: "project".into(),
        ..Default::default()
    }
}

#[test]
fn settled_turn_invalidation_refreshes_only_implicated_and_shared_cwds() {
    let mut s = state::ShellState::default();
    s.project_run_discovery_enabled = true;
    s.projects = vec![
        discovery_project("app", "/repo/app"),
        discovery_project("twin", "/repo/app"),
        discovery_project("web", "/repo/web"),
        discovery_project("site", "/repo/web/apps/site"),
        discovery_project("other", "/repo/other"),
    ];
    let mut nested = thread("t-nested", "web");
    nested.working_directory = "/repo/web/apps/site".into();
    s.threads = vec![
        thread("t-app", "app"),
        thread("t-twin", "twin"),
        nested,
        thread("t-other", "other"),
    ];
    let t0 = std::time::Instant::now();
    for cwd in ["/repo/app", "/repo/web", "/repo/web/apps/site", "/repo/other"] {
        state::record_project_discovery_success(&mut s, cwd, Vec::new(), t0);
    }

    assert!(state::invalidate_settled_turn_project_discovery_for_threads(
        &mut s,
        &["t-app".to_string(), "t-twin".to_string()],
    ));
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    assert!(!s.project_discovery_cache["/repo/web"].refetch_pending);
    assert!(!s.project_discovery_cache["/repo/web/apps/site"].refetch_pending);
    assert!(!s.project_discovery_cache["/repo/other"].refetch_pending);
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(1));
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert!(s.project_discovery_cache["/repo/app"].in_flight);
    assert!(!s.project_discovery_cache["/repo/web"].in_flight);
    assert!(!s.project_discovery_cache["/repo/web/apps/site"].in_flight);
    assert!(!s.project_discovery_cache["/repo/other"].in_flight);
    state::record_project_discovery_success(
        &mut s,
        "/repo/app",
        Vec::new(),
        t0 + std::time::Duration::from_secs(1),
    );

    assert!(state::invalidate_settled_turn_project_discovery_for_threads(
        &mut s,
        &["t-app".to_string(), "t-nested".to_string()],
    ));
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    assert!(s.project_discovery_cache["/repo/web/apps/site"].refetch_pending);
    assert!(!s.project_discovery_cache["/repo/web"].refetch_pending);
    assert!(!s.project_discovery_cache["/repo/other"].refetch_pending);
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(2));
    assert_eq!(
        requests,
        vec![
            "/repo/app".to_string(),
            "/repo/web/apps/site".to_string(),
        ]
    );
    assert!(!s.project_discovery_cache["/repo/web"].in_flight);
    assert!(!s.project_discovery_cache["/repo/other"].in_flight);
}

#[test]
fn settled_turn_invalidation_does_not_duplicate_in_flight_request() {
    let mut s = state::ShellState::default();
    s.project_run_discovery_enabled = true;
    s.projects = vec![discovery_project("app", "/repo/app")];
    s.threads = vec![thread("t-app", "app")];
    let t0 = std::time::Instant::now();
    let (requests, _) = project_run_discovery_poll_at(&mut s, t0);
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert!(s.project_discovery_cache["/repo/app"].in_flight);

    assert!(state::invalidate_settled_turn_project_discovery_for_threads(
        &mut s,
        &["t-app".to_string()],
    ));
    assert!(s.project_discovery_cache["/repo/app"].in_flight);
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_millis(500));
    assert!(requests.is_empty());

    state::record_project_discovery_success(
        &mut s,
        "/repo/app",
        Vec::new(),
        t0 + std::time::Duration::from_millis(500),
    );
    assert!(!s.project_discovery_cache["/repo/app"].in_flight);
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(1));
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert!(s.project_discovery_cache["/repo/app"].in_flight);
    assert!(!s.project_discovery_cache["/repo/app"].refetch_pending);

    state::record_project_discovery_success(
        &mut s,
        "/repo/app",
        Vec::new(),
        t0 + std::time::Duration::from_secs(1),
    );
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(2));
    assert!(requests.is_empty());
}

#[test]
fn settled_turn_invalidation_defers_until_discovery_activation() {
    let mut s = state::ShellState::default();
    s.projects = vec![discovery_project("app", "/repo/app")];
    s.threads = vec![thread("t-app", "app")];
    let t0 = std::time::Instant::now();
    state::record_project_discovery_success(&mut s, "/repo/app", Vec::new(), t0);

    assert!(state::invalidate_settled_turn_project_discovery_for_threads(
        &mut s,
        &["t-app".to_string()],
    ));
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    assert!(
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(1))
            .0
            .is_empty()
    );
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    assert!(!s.project_discovery_cache["/repo/app"].in_flight);

    s.threads_hydrated = true;
    assert_eq!(
        project_run_discovery_activation_step(&mut s, 5.0),
        (false, Some(std::time::Duration::from_millis(500)))
    );
    assert!(
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(2))
            .0
            .is_empty()
    );
    assert_eq!(project_run_discovery_activation_step(&mut s, 5.5), (true, None));
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(3));
    assert_eq!(requests, vec!["/repo/app".to_string()]);
    assert!(!s.project_discovery_cache["/repo/app"].refetch_pending);
}

#[test]
fn settled_turn_invalidation_unresolved_thread_invalidates_all_entries() {
    let mut s = state::ShellState::default();
    s.project_run_discovery_enabled = true;
    s.projects = vec![
        discovery_project("app", "/repo/app"),
        discovery_project("other", "/repo/other"),
    ];
    let t0 = std::time::Instant::now();
    state::record_project_discovery_success(&mut s, "/repo/app", Vec::new(), t0);
    state::record_project_discovery_success(&mut s, "/repo/other", Vec::new(), t0);

    assert!(state::invalidate_settled_turn_project_discovery_for_threads(
        &mut s,
        &["missing-thread".to_string()],
    ));
    assert!(s.project_discovery_cache["/repo/app"].refetch_pending);
    assert!(s.project_discovery_cache["/repo/other"].refetch_pending);
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(1));
    assert_eq!(
        requests,
        vec!["/repo/app".to_string(), "/repo/other".to_string()]
    );
}

#[test]
fn settled_turn_invalidation_uses_worktree_workspace_cwd() {
    let mut s = state::ShellState::default();
    s.project_run_discovery_enabled = true;
    s.projects = vec![
        discovery_project("app", "/repo/app"),
        discovery_project("site", "/repo/worktrees/feat/apps/site"),
    ];
    let mut worktree_thread = thread("t-worktree", "app");
    worktree_thread.env_mode = "worktree".into();
    worktree_thread.worktree_path = "/repo/worktrees/feat".into();
    worktree_thread.working_directory = "/repo/worktrees/feat/apps/site".into();
    s.threads = vec![worktree_thread];
    let t0 = std::time::Instant::now();
    state::record_project_discovery_success(&mut s, "/repo/app", Vec::new(), t0);
    state::record_project_discovery_success(
        &mut s,
        "/repo/worktrees/feat/apps/site",
        Vec::new(),
        t0,
    );

    assert!(state::invalidate_settled_turn_project_discovery_for_threads(
        &mut s,
        &["t-worktree".to_string()],
    ));
    assert!(!s.project_discovery_cache["/repo/app"].refetch_pending);
    assert!(s.project_discovery_cache["/repo/worktrees/feat/apps/site"].refetch_pending);
    let (requests, _) =
        project_run_discovery_poll_at(&mut s, t0 + std::time::Duration::from_secs(1));
    assert_eq!(
        requests,
        vec!["/repo/worktrees/feat/apps/site".to_string()]
    );
}

#[test]
fn local_server_poll_activation_follows_runnable_projects_and_active_runs() {
    let mut s = state::ShellState::default();
    s.home_dir = "/Users/demo".into();
    s.chat_workspace_root = "/Users/demo/Documents/Synara".into();
    s.projects = vec![state::ProjectRow {
        id: "chat".into(),
        name: "Chat".into(),
        root: "/Users/demo/Documents/Synara/thread-1".into(),
        kind: "chat".into(),
        ..Default::default()
    }];
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 5.0),
        ProjectLocalServersPollAction::Idle
    );
    assert!(!s.local_servers_initial_fetch_done);
    assert_eq!(s.local_servers_refresh_due_clock, 0.0);

    s.projects.push(state::ProjectRow {
        id: "app".into(),
        name: "App".into(),
        root: "/repo/app".into(),
        kind: "project".into(),
        ..Default::default()
    });
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 5.0),
        ProjectLocalServersPollAction::Idle
    );
    assert!(!s.local_servers_initial_fetch_done);
    s.project_run_discovery_enabled = true;
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 5.0),
        ProjectLocalServersPollAction::FetchOnce
    );
    assert!(s.local_servers_initial_fetch_done);
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 6.0),
        ProjectLocalServersPollAction::Idle
    );
    assert_eq!(s.local_servers_refresh_due_clock, 0.0);

    s.dev_servers.push(state::DevServerRow {
        project_id: "app".into(),
        ..Default::default()
    });
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 10.0),
        ProjectLocalServersPollAction::FetchAndPoll
    );
    assert_eq!(s.local_servers_refresh_due_clock, 20.0);
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 12.0),
        ProjectLocalServersPollAction::Wait(8.0)
    );
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 20.0),
        ProjectLocalServersPollAction::FetchAndPoll
    );
    assert_eq!(s.local_servers_refresh_due_clock, 30.0);

    s.dev_servers.clear();
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 21.0),
        ProjectLocalServersPollAction::Idle
    );
    assert_eq!(s.local_servers_refresh_due_clock, 0.0);
    assert!(s.local_servers_initial_fetch_done);

    s.projects.clear();
    assert_eq!(
        sidebar_local_servers_poll_action(&mut s, 22.0),
        ProjectLocalServersPollAction::Idle
    );
    assert!(!s.local_servers_initial_fetch_done);
}
