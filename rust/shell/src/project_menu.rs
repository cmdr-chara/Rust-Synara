use crate::{El, Kit, ShellState, TextEdit, col, el, motion, row, state, text, type_};
use crate::workspace_sidebar::thread_sidebar_visible;

fn project_bulk_archive_targets(s: &ShellState, project_id: &str) -> Vec<String> {
    let requested: Vec<String> = s
        .threads
        .iter()
        .filter(|thread| thread.project_id == project_id && thread_sidebar_visible(thread))
        .map(|thread| thread.id.clone())
        .collect();
    crate::commands::bulk_archive_target_ids(&s.threads, &requested)
}

fn begin_project_bulk_archive(s: &mut ShellState, project_id: &str) {
    s.project_menu = None;
    let Some(project_name) = s
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .map(|project| project.name.clone())
    else {
        return;
    };
    let targets = project_bulk_archive_targets(s, project_id);
    if targets.is_empty() {
        crate::commands::push_bulk_archive_empty_toast(s, &project_name);
        return;
    }
    s.archive_project_confirm = Some(state::ProjectBulkArchiveConfirm {
        project_id: project_id.to_string(),
        project_name,
        thread_ids: targets,
    });
}

pub(super) fn request_archive(s: &mut ShellState, id: String) {
    if s.settings_toggles.get("chats-confirm-archive") == Some(&true) {
        s.archive_thread_confirm = Some(id);
    } else {
        crate::commands::send(crate::commands::ShellCommand::ArchiveThread(id));
    }
}

pub(super) fn cancel_project_bulk_archive(s: &mut ShellState) {
    s.archive_project_confirm = None;
    s.archive_thread_confirm = None;
}

pub(super) fn take_project_bulk_archive_command(s: &mut ShellState) -> Option<crate::commands::ShellCommand> {
    if let Some(id) = s.archive_thread_confirm.take() {
        return Some(crate::commands::ShellCommand::ArchiveThread(id));
    }
    let confirm = s.archive_project_confirm.take()?;
    Some(crate::commands::ShellCommand::ArchiveThreads(confirm.thread_ids))
}

pub(super) fn normalize_workspace_root_for_comparison(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let with_forward = trimmed.replace('\\', "/");
    let bytes = with_forward.as_bytes();
    let drive_root = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && with_forward[2..].bytes().all(|byte| byte == b'/');
    let has_unc = with_forward.starts_with("//");
    let prefix = if has_unc {
        "//"
    } else if with_forward.starts_with('/') {
        "/"
    } else {
        ""
    };
    let mut body = with_forward[prefix.len()..].to_string();
    while body.contains("//") {
        body = body.replace("//", "/");
    }
    let body = body.trim_end_matches('/');
    let normalized = if drive_root {
        format!("{}/", &with_forward[..2])
    } else if !body.is_empty() {
        format!("{prefix}{body}")
    } else {
        prefix.to_string()
    };
    let windows_like = (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || has_unc;
    if windows_like {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(super) fn workspace_root_within(candidate: &str, ancestor_root: &str) -> bool {
    let candidate_norm = normalize_workspace_root_for_comparison(candidate);
    let ancestor_norm = normalize_workspace_root_for_comparison(ancestor_root);
    if candidate_norm.is_empty() || ancestor_norm.is_empty() {
        return false;
    }
    if candidate_norm == ancestor_norm {
        return true;
    }
    let prefix = if ancestor_norm.ends_with('/') {
        ancestor_norm
    } else {
        format!("{ancestor_norm}/")
    };
    candidate_norm.starts_with(&prefix)
}

fn project_is_runnable_in_shell(s: &ShellState, project: &state::ProjectRow) -> bool {
    state::project_is_runnable_for_run(project, &s.home_dir, &s.chat_workspace_root)
}

fn project_run_runnable_projects(s: &ShellState) -> Vec<&state::ProjectRow> {
    s.projects
        .iter()
        .filter(|project| project_is_runnable_in_shell(s, project))
        .collect()
}

fn deepest_project_for_cwd<'a>(
    s: &'a ShellState,
    target_path: &str,
) -> Option<&'a state::ProjectRow> {
    let mut best: Option<&state::ProjectRow> = None;
    let mut best_len: isize = -1;
    for project in &s.projects {
        if !project_is_runnable_in_shell(s, project) {
            continue;
        }
        if !workspace_root_within(target_path, &project.root) {
            continue;
        }
        let root_len = project.root.len() as isize;
        if root_len > best_len {
            best = Some(project);
            best_len = root_len;
        }
    }
    best
}

fn local_server_matches_dev_run(server: &state::LocalServerRow, run: &state::DevServerRow) -> bool {
    if run.pid > 0 && (server.pid == run.pid || server.ppid == Some(run.pid)) {
        return true;
    }
    server.cwd.as_deref().is_some_and(|cwd| {
        !cwd.trim().is_empty() && workspace_root_within(cwd, &run.cwd)
    })
}

fn project_menu_local_server<'a>(
    s: &'a ShellState,
    project_id: &str,
) -> Option<&'a state::LocalServerRow> {
    if let Some(run) = s.dev_servers.iter().find(|run| run.project_id == project_id) {
        if let Some(server) = s
            .local_servers
            .iter()
            .find(|server| local_server_matches_dev_run(server, run))
        {
            return Some(server);
        }
    }
    for server in &s.local_servers {
        let Some(cwd) = server
            .cwd
            .as_deref()
            .filter(|cwd| !cwd.trim().is_empty())
        else {
            continue;
        };
        if let Some(project) = deepest_project_for_cwd(s, cwd) {
            if project.id == project_id {
                return Some(server);
            }
        }
    }
    None
}

fn local_server_first_url(server: &state::LocalServerRow) -> Option<String> {
    server.addresses.iter().find_map(|address| {
        address
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
    })
}

pub(super) fn local_server_address_label(server: &state::LocalServerRow) -> String {
    let mut ports = server.ports.clone();
    if ports.is_empty() {
        if let Some(port) = server
            .addresses
            .iter()
            .map(|address| address.port)
            .find(|port| *port > 0)
        {
            ports.push(port);
        }
    }
    if ports.is_empty() {
        return "localhost".to_string();
    }
    ports
        .iter()
        .map(|port| format!("localhost:{port}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn project_saved_primary_run_script(project: &state::ProjectRow) -> Option<&state::ProjectScriptRow> {
    project
        .scripts
        .iter()
        .find(|script| !script.run_on_worktree_create)
}

fn open_project_run_dialog(s: &mut ShellState, project_id: &str) {
    let Some(project) = s
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .cloned()
    else {
        return;
    };
    let discovered = s
        .project_discovered_targets
        .get(project_id)
        .cloned()
        .unwrap_or_default();
    let (command, cwd) = match state::select_primary_project_run_command(&project, &discovered) {
        Some(target) => (target.command, target.cwd),
        None => (String::new(), project.root.clone()),
    };
    s.project_menu = None;
    s.project_menu_space_open = false;
    s.project_run_dialog_project = Some(project_id.to_string());
    s.project_run_dialog_input = TextEdit::new(command);
    s.project_run_dialog_cwd = cwd;
    let root_cwd = project.root.trim().to_string();
    let needs_discovery = s.project_run_discovery_enabled
        && project_saved_primary_run_script(&project).is_none()
        && !root_cwd.is_empty()
        && s.project_discovery_requested.get(project_id).map(String::as_str)
            != Some(root_cwd.as_str());
    if needs_discovery {
        let now = std::time::Instant::now();
        let cached = s.project_discovery_cache.get(&root_cwd).cloned();
        let mut dispatch = false;
        match cached {
            Some(entry) if state::project_discovery_cache_fresh(&entry, now) => {
                state::apply_project_discovered_targets(s, project_id, entry.targets);
            }
            Some(entry)
                if entry.in_flight
                    || entry.next_retry_at.is_some()
                    || entry.failures > state::PROJECT_DISCOVERY_RETRY_LIMIT => {}
            Some(_) => dispatch = true,
            None => dispatch = true,
        }
        s.project_discovery_requested
            .insert(project_id.to_string(), root_cwd.clone());
        if dispatch {
            state::begin_project_discovery_request(s, &root_cwd, true);
            crate::commands::send(crate::commands::ShellCommand::DiscoverProjectScripts {
                cwd: root_cwd,
            });
        }
    }
}

pub(super) fn close_project_run_dialog(s: &mut ShellState) {
    s.project_run_dialog_project = None;
    s.project_run_dialog_input = TextEdit::default();
    s.project_run_dialog_cwd.clear();
}

fn normalize_project_script_id(value: &str) -> String {
    let mut cleaned = String::new();
    let mut pending_separator = false;
    for ch in value.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            cleaned.push(ch);
            pending_separator = false;
        } else if !pending_separator && !cleaned.is_empty() {
            cleaned.push('-');
            pending_separator = true;
        }
    }
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        return "script".to_string();
    }
    cleaned.chars().take(64).collect::<String>().trim_end_matches('-').to_string()
}

fn next_project_script_id(name: &str, existing_ids: &[String]) -> String {
    let base = normalize_project_script_id(name);
    if !existing_ids.iter().any(|id| id == &base) {
        return base;
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing_ids.iter().any(|id| id == &candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn upsert_project_run_command_scripts(
    scripts: &[state::ProjectScriptRow],
    command: &str,
) -> Option<Vec<state::ProjectScriptRow>> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    if let Some(existing) = scripts.iter().find(|script| !script.run_on_worktree_create) {
        if existing.command == command {
            return None;
        }
        return Some(
            scripts
                .iter()
                .map(|script| {
                    if script.id == existing.id {
                        state::ProjectScriptRow {
                            command: command.to_string(),
                            ..script.clone()
                        }
                    } else {
                        script.clone()
                    }
                })
                .collect(),
        );
    }
    let existing_ids: Vec<String> = scripts.iter().map(|script| script.id.clone()).collect();
    let id = next_project_script_id("dev", &existing_ids);
    let mut updated = scripts.to_vec();
    updated.push(state::ProjectScriptRow {
        id,
        name: "dev".to_string(),
        command: command.to_string(),
        icon: "play".to_string(),
        run_on_worktree_create: false,
    });
    Some(updated)
}

fn submit_project_run_dialog(s: &mut ShellState) {
    let Some(project_id) = s.project_run_dialog_project.clone() else {
        return;
    };
    let command = s.project_run_dialog_input.text.trim().to_string();
    if command.is_empty() {
        return;
    }
    let dialog_cwd = s.project_run_dialog_cwd.clone();
    let Some(project) = s
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .cloned()
    else {
        close_project_run_dialog(s);
        return;
    };
    let project_name = project.name.clone();
    let project_root = project.root.clone();
    let scripts = project.scripts.clone();
    let discovered = s
        .project_discovered_targets
        .get(&project_id)
        .cloned()
        .unwrap_or_default();
    let selection_cwd = state::select_primary_project_run_command(&project, &discovered)
        .map(|target| target.cwd)
        .filter(|cwd| !cwd.trim().is_empty());
    let cwd = selection_cwd
        .unwrap_or_else(|| {
            if dialog_cwd.trim().is_empty() {
                project_root.clone()
            } else {
                dialog_cwd
            }
        });
    let existing_run = s
        .dev_servers
        .iter()
        .any(|run| run.project_id == project_id);
    close_project_run_dialog(s);
    if let Some(updated) = upsert_project_run_command_scripts(&scripts, &command) {
        crate::commands::send(crate::commands::ShellCommand::PersistProjectRunScripts(
            project_id.clone(),
            updated,
        ));
    }
    if existing_run {
        return;
    }
    let started_at = crate::commands::now_iso();
    s.dev_servers.push(state::DevServerRow {
        project_id: project_id.clone(),
        command: command.clone(),
        cwd: cwd.clone(),
        pid: 0,
        started_at,
        status: "starting".to_string(),
    });
    crate::commands::send(crate::commands::ShellCommand::StartProjectDevServer {
        project_id,
        project_name,
        project_root,
        command,
        cwd,
    });
}

fn stop_project_dev_server_from_menu(s: &mut ShellState, project_id: &str) {
    s.project_menu = None;
    s.project_menu_space_open = false;
    s.dev_servers.retain(|run| run.project_id != project_id);
    crate::commands::send(crate::commands::ShellCommand::StopDevServer(
        project_id.to_string(),
    ));
}

pub(super) fn project_run_dialog_overlay(s: &ShellState, k: &Kit) -> El {
    let Some(project_id) = s.project_run_dialog_project.as_deref() else {
        return el().key("project-run-dialog-none").w(0.0).h(0.0).into();
    };
    let project_name = s
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .map(|project| project.name.clone())
        .unwrap_or_else(|| "Project".to_string());
    let valid = !s.project_run_dialog_input.text.trim().is_empty();
    let existing_run = s
        .dev_servers
        .iter()
        .any(|run| run.project_id == project_id);
    let can_submit = valid && !existing_run;
    let destructive = if s.ui_dark_theme() {
        crate::theme::c("#f87171")
    } else {
        crate::theme::c("#dc2626")
    };
    let mut card = motion::dialog_pop_motion(
        col().key("project-run-dialog")
            .w(420.0)
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(16.0)
            .py(16.0)
            .gap(12.0),
    )
    .child(
        row().key("project-run-dialog-title-row")
            .gap(8.0)
            .items_center()
            .child(
                rune::icon(&crate::central_icons::CI_PLAY_FILLED, 16.0)
                    .color(crate::theme::c("#10b981")),
            )
            .child(
                text("Start dev".to_string())
                    .font(type_::title())
                    .color(k.c.text_base),
            ),
    )
    .child(
        text(project_name)
            .font(type_::body())
            .color(k.c.text_muted),
    )
    .child(
        col().key("project-run-dialog-field")
            .w_full()
            .gap(4.0)
            .child(
                text("Command".to_string())
                    .font(type_::body())
                    .color(k.c.text_muted),
            )
            .child(
                row().key("project-run-dialog-input-row")
                    .w_full()
                    .px(8.0)
                    .py(6.0)
                    .radius(7.0)
                    .border(1.0, k.c.border_base)
                    .child(
                        rune::text_input(&s.project_run_dialog_input, rune::TextStyle::new(13.0, 400.0))
                            .key("project-run-dialog-input")
                            .grow(1.0)
                            .color(k.c.text_base)
                            .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                            .placeholder("e.g. npm run dev", k.c.text_muted)
                            .autofocus()
                            .on_edit(|s: &mut ShellState| &mut s.project_run_dialog_input)
                            .on_submit(|s: &mut ShellState, _tx| submit_project_run_dialog(s)),
                    ),
            ),
    );
    if !valid {
        card = card.child(
            el().key("project-run-dialog-error").child(
                text("Enter a command to run.".to_string())
                    .font(type_::body())
                    .color(destructive)
                    .wrap(),
            ),
        );
    }
    let mut run_button = el().key("project-run-dialog-run")
        .role("button")
        .label("Run")
        .px(12.0)
        .py(6.0)
        .radius(7.0)
        .fill(k.c.text_accent)
        .disabled(!can_submit)
        .opacity(if can_submit { 1.0 } else { 0.45 })
        .child(
            row().gap(6.0).items_center()
                .child(
                    rune::icon(&crate::central_icons::CI_PLAY_FILLED, 12.0)
                        .color(crate::theme::c("#ffffff")),
                )
                .child(
                    text("Run".to_string())
                        .font(type_::body())
                        .color(crate::theme::c("#ffffff")),
                ),
        );
    if can_submit {
        run_button = run_button.on_press(|s: &mut ShellState| submit_project_run_dialog(s));
    }
    card = card.child(
        row().key("project-run-dialog-buttons")
            .w_full()
            .gap(8.0)
            .items_center()
            .child(el().key("project-run-dialog-spacer").grow(1.0))
            .child(
                el().key("project-run-dialog-cancel")
                    .role("button")
                    .label("Cancel")
                    .px(12.0)
                    .py(6.0)
                    .radius(7.0)
                    .border(1.0, k.c.border_base)
                    .child(
                        text("Cancel".to_string())
                            .font(type_::body())
                            .color(k.c.text_base),
                    )
                    .on_press(close_project_run_dialog),
            )
            .child(run_button),
    );
    el().key("project-run-dialog-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            el().key("project-run-dialog-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(crate::theme::c("#000000").alpha(0.4))
                .on_press(close_project_run_dialog),
        )
        .child(card)
        .into()
}

pub(super) fn project_menu_overlay(s: &ShellState, k: &Kit) -> El {
    let Some((project_id, x, y)) = s.project_menu.clone() else {
        return el().key("project-menu-none");
    };
    let Some(project) = s.projects.iter().find(|project| project.id == project_id) else {
        return el().key("project-menu-none");
    };
    let root = project.root.clone();
    let pinned = project.pinned;
    let current_space_id = project.space_id.clone();
    let has_archivable_threads = !project_bulk_archive_targets(s, &project_id).is_empty();
    let dev_running = s
        .dev_servers
        .iter()
        .any(|run| run.project_id == project_id);
    let open_dev_server = project_menu_local_server(s, &project_id)
        .and_then(|server| {
            local_server_first_url(server)
                .map(|url| (url, local_server_address_label(server)))
        });
    fn pmenu_row(key: &str, icon: &'static rune::Icon, label: &str, k: &Kit) -> El {
        row().key(format!("project-menu-{key}"))
            .role("button")
            .label(label.to_string())
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(8.0)
            .radius(6.0)
            .items_center()
            .hover_fill(k.c.layer_02)
            .child(rune::icon(icon, 12.0).color(k.c.text_muted))
            .child(
                text(label.to_string())
                    .font(type_::body())
                    .color(k.c.text_base),
            )
    }
    fn pmenu_space_radio(key: &str, label: &str, selected: bool, k: &Kit) -> El {
        let row_el = row().key(format!("project-menu-{key}"))
            .role("button")
            .label(label.to_string())
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(8.0)
            .radius(6.0)
            .items_center()
            .hover_fill(k.c.layer_02)
            .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 12.0).color(k.c.text_muted))
            .child(
                text(label.to_string())
                    .font(type_::body())
                    .color(k.c.text_base),
            )
            .child(el().key(format!("project-menu-{key}-spacer")).grow(1.0));
        if selected {
            row_el.child(
                rune::icon(&rune_theme_opencode::icons::CHECK, 12.0).color(k.c.text_accent),
            )
        } else {
            row_el
        }
    }
    fn pmenu_sep(key: &str, k: &Kit) -> El {
        el().key(format!("project-menu-{key}"))
            .h(1.0)
            .w_full()
            .my(3.0)
            .fill(k.c.border_base)
            .into()
    }
    let mut panel = col().key("project-menu")
        .w(200.0)
        .py(4.0)
        .px(4.0)
        .gap(1.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .pin(Some(x), Some(y), None, None);
    panel = panel.child(
        pmenu_row(
            "open-in-finder",
            &rune_theme_opencode::icons::FOLDER,
            "Open in Finder",
            k,
        )
        .on_press_tx({
            let root = root.clone();
            move |s: &mut ShellState, tx: &mut rune::Tx| {
                if let Err(error) = tx.reveal_path(&root) {
                    let description = match error {
                        rune::OpenPathError::Failed(why) => why,
                        _ => "An unknown error occurred opening the folder.".to_string(),
                    };
                    crate::commands::push_error_toast(s, "Unable to open in Finder", &description);
                }
                s.project_menu = None;
                s.project_menu_space_open = false;
            }
        }),
    );
    let pid_kanban = project_id.clone();
    panel = panel.child(
        pmenu_row(
            "open-in-kanban",
            &crate::central_icons::CI_COLUMNS_3_WIDE,
            "Open in Kanban",
            k,
        )
        .on_press(move |s: &mut ShellState| {
            s.project_menu = None;
            s.project_menu_space_open = false;
            s.surface = "tasks".into();
            s.tasks_view = "kanban".into();
            s.kanban_project_id = Some(pid_kanban.clone());
            crate::commands::send(crate::commands::ShellCommand::FetchTodos);
        }),
    );
    panel = panel.child(
        pmenu_row(
            "copy-path",
            &rune_theme_opencode::icons::COPY,
            "Copy Path",
            k,
        )
        .on_press_tx({
            let root = root.clone();
            move |s: &mut ShellState, tx: &mut rune::Tx| {
                tx.copy(root.clone());
                let id = s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0) + 1;
                s.toasts.push(state::ToastRow {
                    id,
                    title: "Path copied".into(),
                    body: root.clone(),
                    ..Default::default()
                });
                s.project_menu = None;
                s.project_menu_space_open = false;
            }
        }),
    );
    panel = panel.child(pmenu_sep("sep-space", k));
    if dev_running {
        let pid_stop = project_id.clone();
        panel = panel.child(
            pmenu_row(
                "stop-dev",
                &crate::central_icons::CI_STOP_FILLED,
                "Stop dev",
                k,
            )
            .on_press(move |s: &mut ShellState| {
                stop_project_dev_server_from_menu(s, &pid_stop);
            }),
        );
    } else {
        let pid_start = project_id.clone();
        panel = panel.child(
            pmenu_row(
                "start-dev",
                &crate::central_icons::CI_PLAY_FILLED,
                "Start dev",
                k,
            )
            .on_press(move |s: &mut ShellState| {
                open_project_run_dialog(s, &pid_start);
            }),
        );
    }
    if let Some((url, label)) = open_dev_server {
        panel = panel.child(
            pmenu_row(
                "open-dev-server",
                &crate::central_icons::CI_EXTERNAL,
                "Open dev server",
                k,
            )
            .on_press_tx(move |s: &mut ShellState, tx: &mut rune::Tx| {
                s.project_menu = None;
                s.project_menu_space_open = false;
                if let Err(error) = tx.open_url(&url) {
                    let description = match error {
                        rune::OpenUrlError::Failed(why) => why,
                        _ => "Unable to open the local server.".to_string(),
                    };
                    crate::commands::push_error_toast(
                        s,
                        &format!("Unable to open {label}"),
                        &description,
                    );
                }
            }),
        );
    }
    panel = panel.child(
        pmenu_row(
            "move-to-space",
            &rune_theme_opencode::icons::FOLDER,
            "Move to space",
            k,
        )
        .on_press(|s: &mut ShellState| {
            s.project_menu_space_open = !s.project_menu_space_open;
        }),
    );
    panel = panel.child(pmenu_sep("sep-pin", k));
    let pid_pin = project_id.clone();
    let pin_label = if pinned { "Unpin project" } else { "Pin project" };
    panel = panel.child(
        pmenu_row("toggle-pin", &crate::central_icons::CI_PIN, pin_label, k)
            .on_press(move |s: &mut ShellState| {
                let next = match s.projects.iter_mut().find(|project| project.id == pid_pin) {
                    Some(project) => {
                        project.pinned = !project.pinned;
                        project.pinned
                    }
                    None => {
                        s.project_menu = None;
                        s.project_menu_space_open = false;
                        return;
                    }
                };
                crate::commands::send(crate::commands::ShellCommand::PinProject(
                    pid_pin.clone(),
                    next,
                ));
                s.project_menu = None;
                s.project_menu_space_open = false;
            }),
    );
    let mut submenu = col().key("project-menu-space-submenu")
        .w(200.0)
        .py(4.0)
        .px(4.0)
        .gap(1.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .pin(Some(x + 204.0), Some(y + 62.0), None, None);
    let pid_void = project_id.clone();
    submenu = submenu.child(
        pmenu_space_radio("space-void", "Void", current_space_id.is_none(), k)
            .on_press(move |s: &mut ShellState| {
                move_project_to_space_from_menu(s, &pid_void, None);
            }),
    );
    for (space_id, space_name) in &s.spaces {
        let selected = current_space_id.as_deref() == Some(space_id.as_str());
        let sid = space_id.clone();
        let pid = project_id.clone();
        submenu = submenu.child(
            pmenu_space_radio(
                &format!("space-id-{space_id}"),
                space_name,
                selected,
                k,
            )
            .on_press(move |s: &mut ShellState| {
                move_project_to_space_from_menu(s, &pid, Some(sid.clone()));
            }),
        );
    }
    submenu = submenu.child(pmenu_sep("space-sep", k));
    let pid_new_space = project_id.clone();
    submenu = submenu.child(
        pmenu_row(
            "new-space",
            &rune_theme_opencode::icons::PLUS,
            "New space…",
            k,
        )
        .on_press(move |s: &mut ShellState| {
            open_space_creator_for_project(s, &pid_new_space);
        }),
    );
    if has_archivable_threads {
        panel = panel.child(pmenu_sep("sep-threads", k));
        let pid = project_id;
        panel = panel.child(
            pmenu_row(
                "archive-threads",
                &crate::central_icons::CI_ARCHIVE,
                "Archive threads",
                k,
            )
            .on_press(move |s: &mut ShellState| begin_project_bulk_archive(s, &pid)),
        );
    }
    let mut layer = el().key("project-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| {
            s.project_menu = None;
            s.project_menu_space_open = false;
        })
        .child(panel);
    if s.project_menu_space_open {
        layer = layer.child(submenu);
    }
    layer.into()
}

fn move_project_to_space_from_menu(
    s: &mut ShellState,
    project_id: &str,
    next_space_id: Option<String>,
) {
    let previous = {
        let Some(project) = s.projects.iter_mut().find(|project| project.id == project_id) else {
            s.project_menu = None;
            s.project_menu_space_open = false;
            return;
        };
        if project.space_id == next_space_id {
            return;
        }
        let previous = project.space_id.clone();
        project.space_id = next_space_id.clone();
        previous
    };
    s.project_menu = None;
    s.project_menu_space_open = false;
    crate::commands::send(crate::commands::ShellCommand::MoveProjectToSpace(
        project_id.to_string(),
        previous,
        next_space_id,
    ));
}

fn open_space_creator_for_project(s: &mut ShellState, project_id: &str) {
    s.project_menu = None;
    s.project_menu_space_open = false;
    s.space_creator_project = Some(project_id.to_string());
    s.space_creator_input = TextEdit::default();
    s.space_creator_error.clear();
}

pub(super) fn close_space_creator(s: &mut ShellState) {
    if s.hub_form.saving || s.canvas_library.creating {
        return;
    }
    s.canvas_library.close_menu();
    s.canvas_library.naming = None;
    s.canvas_library.renaming = None;
    s.canvas_library.organizing = false;
    s.hub_form = Default::default();
    s.space_creator_project = None;
    s.space_creator_input = TextEdit::default();
    s.space_creator_error.clear();
}

fn space_creator_name_error(s: &ShellState, name: &str) -> Option<&'static str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Some("Enter a name.");
    }
    let lower = trimmed.to_lowercase();
    if lower == "void"
        || s.spaces
            .iter()
            .any(|(_, space_name)| space_name.trim().to_lowercase() == lower)
    {
        return Some("That name is already taken.");
    }
    None
}

fn submit_space_creator(s: &mut ShellState) {
    if s.canvas_library.naming.is_some() {
        return crate::canvas_library::submit(s);
    }
    if s.hub_form.open {
        return crate::hubs::submit(s);
    }
    let Some(project_id) = s.space_creator_project.clone() else {
        return;
    };
    let name = s.space_creator_input.text.trim().to_string();
    if let Some(error) = space_creator_name_error(s, &name) {
        s.space_creator_error = error.to_string();
        return;
    }
    let previous_space_id = s
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| project.space_id.clone());
    let space_id = crate::commands::new_space_id();
    s.spaces.push((space_id.clone(), name.clone()));
    if let Some(project) = s.projects.iter_mut().find(|project| project.id == project_id) {
        project.space_id = Some(space_id.clone());
    }
    s.space_creator_project = None;
    s.space_creator_input = TextEdit::default();
    s.space_creator_error.clear();
    crate::commands::send(crate::commands::ShellCommand::CreateSpaceForProject {
        project_id,
        previous_space_id,
        space_id,
        name,
        icon: "bag".to_string(),
    });
}

pub(super) fn space_creator_overlay(s: &ShellState, k: &Kit) -> El {
    let hub = s.hub_form.open;
    let canvas = s.canvas_library.naming.is_some();
    let busy = s.hub_form.saving || s.canvas_library.creating;
    let (title, description, create) = if let Some(resource) = s.canvas_library.naming {
        let title = match (s.canvas_library.renaming.is_some(), resource) {
            _ if s.canvas_library.organizing => "Rename and organize",
            (true, crate::canvas_library::Resource::Canvas) => "Rename canvas",
            (true, crate::canvas_library::Resource::Folder) => "Rename folder",
            _ => resource.title(),
        };
        (title, "", "Save")
    } else if hub {
        ("New hub", "Create a hub for coordinated work across repositories.", "Create hub")
    } else {
        ("New space", "Group projects into a focused work context. Projects you add while a space is open land in it.", "Create space")
    };
    if !hub && !canvas && s.space_creator_project.is_none() {
        return el().key("space-creator-none").w(0.0).h(0.0).into();
    }
    let destructive = if s.ui_dark_theme() {
        crate::theme::c("#f87171")
    } else {
        crate::theme::c("#dc2626")
    };
    let mut card = motion::dialog_pop_motion(
        col().key("space-creator-card")
            .modal(true, close_space_creator)
            .w_full()
            .max_w(if canvas { 512.0 } else { 400.0 })
            .radius(if canvas { 22.0 } else { 12.0 })
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(16.0)
            .py(16.0)
            .gap(12.0)
            .shadow(12.0, 32.0, crate::theme::c("#000000").alpha(if canvas { 0.18 } else { 0.0 })),
    )
    .child(if canvas {
        row().key("canvas-dialog-title").w_full().items_center()
            .child(text(title).font(rune::TextStyle::new(18.0, 600.0)).color(k.c.text_base))
            .child(el().key("canvas-dialog-spacer").grow(1.0))
            .child(el().key("canvas-dialog-close").role("button").label("Close")
                .focusable(true).press_on_return().disabled(busy).size(24.0, 24.0).center()
                .child(rune::icon(&rune_theme_opencode::icons::CLOSE, 14.0).color(k.c.text_muted))
                .on_press(close_space_creator))
    } else {
        text(title).font(type_::title()).color(k.c.text_base)
    })
    .children((!description.is_empty()).then(|| {
        text(description).w(366.0)
            .font(type_::body())
            .color(k.c.text_muted)
            .wrap()
    }))
    .child(
        col().key("space-creator-name-field")
            .w_full()
            .gap(4.0)
            .child(text("Name".to_string()).font(type_::body()).color(k.c.text_muted))
            .child(
                row().key("space-creator-input-row")
                    .w_full()
                    .focus_within_ring(if canvas { 2.0 } else { 0.0 }, -1.0, k.c.text_accent)
                    .px(8.0)
                    .py(if canvas { 4.0 } else { 6.0 })
                    .radius(7.0)
                    .border(1.0, k.c.border_base)
                    .child(
                        rune::text_input(&s.space_creator_input, type_::body())
                            .key("space-creator-input")
                            .grow(1.0)
                            .color(k.c.text_base)
                            .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                            .label(if canvas { "Name" } else if hub { "Hub name" } else { "Space name" })
                            .disabled(busy || s.hub_form.attempt.is_some())
                            .placeholder(if canvas { "" } else if hub { "Hub name" } else { "Work" }, k.c.text_muted)
                            .autofocus()
                            .on_edit(|s: &mut ShellState| &mut s.space_creator_input)
                            .on_submit(|s: &mut ShellState, _tx| submit_space_creator(s)),
                    ),
            ),
    );
    if canvas && (s.canvas_library.renaming.is_none() || s.canvas_library.organizing) {
        card = card.child(crate::canvas_library::fields(s, k));
    }
    if hub {
        card = card.child(crate::hubs::fields(s, k));
    }
    if !s.space_creator_error.is_empty() {
        card = card.child(
            el().key("space-creator-error").child(
                text(s.space_creator_error.clone()).w(366.0)
                    .font(type_::body())
                    .color(destructive)
                    .wrap(),
            ),
        );
    }
    let buttons = row().key("space-creator-buttons")
            .w_full()
            .gap(8.0)
            .child(el().key("space-creator-spacer").grow(1.0))
            .child(
                el().key("space-creator-cancel")
                    .role("button")
                    .label("Cancel")
                    .px(12.0)
                    .py(6.0)
                    .radius(7.0)
                    .disabled(busy)
                    .focusable(true).press_on_return()
                    .border(if canvas { 0.0 } else { 1.0 }, k.c.border_base)
                    .child(text("Cancel".to_string()).font(type_::body()).color(k.c.text_base))
                    .on_press(close_space_creator),
            )
            .child(
                el().key("space-creator-create")
                    .role("button")
                    .label(create)
                    .disabled(busy || (canvas && s.space_creator_input.text.trim().is_empty()))
                    .px(12.0)
                    .py(6.0)
                    .radius(7.0)
                    .focusable(true).press_on_return()
                    .fill(if canvas { k.c.text_base } else { k.c.text_accent })
                    .child(
                        text(create)
                            .font(type_::body())
                            .color(if canvas { k.c.bg_base } else { crate::theme::c("#ffffff") }),
                    )
                    .on_press(|s: &mut ShellState| submit_space_creator(s)),
            );
    if canvas {
        card = card.child(buttons.mt(14.0));
    } else {
        card = card.child(buttons);
    }
    if let Some(menu) = crate::canvas_library::popup(s, k) {
        card = card.child(menu);
    }
    el().key("space-creator-layer")
        .px(if canvas { 16.0 } else { 0.0 })
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            el().key("space-creator-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(crate::theme::c("#000000").alpha(if canvas { 0.6 } else { 0.4 }))
                .on_press(close_space_creator),
        )
        .child(card)
        .into()
}

pub(super) fn archive_project_confirm_overlay(s: &ShellState, k: &Kit, win_w: f32, win_h: f32) -> El {
    let (title, description) = if let Some(id) = &s.archive_thread_confirm {
        let name = s.threads.iter().find(|t| &t.id == id).map_or("this thread", |t| t.title.as_str());
        ("Archive thread?".to_string(), format!("Archive {name}? You can restore it from the archive."))
    } else if let Some(confirm) = &s.archive_project_confirm {
        crate::commands::bulk_archive_confirmation_lines(&confirm.project_name, confirm.thread_ids.len())
    } else {
        return el().key("archive-project-confirm-none").w(0.0).h(0.0).into();
    };
    confirmation_overlay(s,k,win_w,win_h,title,description,cancel_project_bulk_archive,|s| {
        if let Some(command) = take_project_bulk_archive_command(s) {
            crate::commands::send(command);
        }
    })
}

pub(super) fn confirmation_overlay(
    s: &ShellState, k: &Kit, win_w: f32, win_h: f32, title: String, description: String,
    cancel: fn(&mut ShellState), confirm: fn(&mut ShellState),
) -> El {
    let dark = s.ui_dark_theme();
    let card = motion::dialog_pop_motion(
        col().key("archive-project-confirm")
            .w(400.0)
            .radius(14.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(20.0)
            .py(16.0)
            .gap(10.0),
    )
        .child(
            text(title)
                .font(rune::TextStyle::new(15.0, 500.0))
                .color(k.c.text_base),
        )
        .child(
            text(description)
                .font(type_::body())
                .color(k.c.text_muted)
                .wrap(),
        )
        .child(
            row().key("archive-project-confirm-actions")
                .w_full()
                .items_center()
                .gap(8.0)
                .child(el().key("archive-project-confirm-spacer").grow(1.0))
                .child(
                    el().key("archive-project-confirm-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .child(
                            text("Cancel".to_string())
                                .font(type_::body())
                                .color(k.c.text_base),
                        )
                        .on_press(cancel),
                )
                .child(
                    el().key("archive-project-confirm-submit")
                        .role("button")
                        .label("Confirm")
                        .px(12.0)
                        .py(5.0)
                        .radius(7.0)
                        .fill(k.c.text_accent)
                        .child(
                            text("Confirm".to_string())
                                .font(type_::body())
                                .color(crate::theme::c("#ffffff")),
                        )
                        .on_press(confirm),
                ),
        );
    let x_shift = (win_w - 1200.0) * 0.5;
    let y_shift = (win_h - 800.0) * 0.5;
    el().key("archive-project-confirm-overlay")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(crate::theme::c(if dark { "#00000066" } else { "#00000033" }))
        .modal_trap()
        .child(
            el().key("archive-project-confirm-pos")
                .pin(Some(400.0 + x_shift), Some(320.0 + y_shift), None, None)
                .child(card),
        )
        .into()
}

const PROJECT_RUN_DISCOVERY_ACTIVATION_DELAY: std::time::Duration =
    std::time::Duration::from_millis(500);

pub(super) fn project_run_discovery_activation_step(
    s: &mut ShellState,
    clock: f64,
) -> (bool, Option<std::time::Duration>) {
    if s.project_run_discovery_enabled || !s.threads_hydrated {
        return (false, None);
    }
    let due = s.project_run_discovery_activation_due_clock;
    if due <= 0.0 {
        s.project_run_discovery_activation_due_clock =
            clock + PROJECT_RUN_DISCOVERY_ACTIVATION_DELAY.as_secs_f64();
        return (false, Some(PROJECT_RUN_DISCOVERY_ACTIVATION_DELAY));
    }
    if clock < due {
        return (
            false,
            Some(std::time::Duration::from_secs_f64((due - clock).max(0.0))),
        );
    }
    s.project_run_discovery_activation_due_clock = 0.0;
    s.project_run_discovery_enabled = true;
    (true, None)
}

struct ProjectDiscoveryCandidate {
    project_id: String,
    cwd: String,
    new_mount: bool,
}

pub(super) fn project_run_discovery_poll_at(
    s: &mut ShellState,
    now: std::time::Instant,
) -> (Vec<String>, Option<std::time::Duration>) {
    let present_ids: std::collections::HashSet<String> =
        s.projects.iter().map(|project| project.id.clone()).collect();
    s.project_discovery_requested
        .retain(|project_id, _| present_ids.contains(project_id));
    s.project_discovered_targets
        .retain(|project_id, _| present_ids.contains(project_id));
    if !s.project_run_discovery_enabled {
        return (Vec::new(), None);
    }
    let candidates: Vec<ProjectDiscoveryCandidate> = s
        .projects
        .iter()
        .filter_map(|project| {
            if !project_is_runnable_in_shell(s, project) {
                return None;
            }
            if project_saved_primary_run_script(project).is_some() {
                return None;
            }
            let cwd = project.root.trim();
            if cwd.is_empty() {
                return None;
            }
            let new_mount = s
                .project_discovery_requested
                .get(&project.id)
                .map(String::as_str)
                != Some(cwd);
            Some(ProjectDiscoveryCandidate {
                project_id: project.id.clone(),
                cwd: cwd.to_string(),
                new_mount,
            })
        })
        .collect();

    let mut requests: Vec<String> = Vec::new();
    let mut wake_after: Option<std::time::Duration> = None;
    for candidate in candidates {
        if candidate.new_mount
            && s.project_discovery_requested
                .get(&candidate.project_id)
                .is_some_and(|previous| previous != &candidate.cwd)
        {
            s.project_discovered_targets.remove(&candidate.project_id);
        }
        let cache_state = s.project_discovery_cache.get(&candidate.cwd).map(|entry| {
            (
                entry.in_flight,
                entry.next_retry_at,
                entry.fetched_at,
                entry.failures,
                entry.refetch_pending,
            )
        });
        if candidate.new_mount
            || !s
                .project_discovered_targets
                .contains_key(&candidate.project_id)
        {
            if let Some(targets) = s
                .project_discovery_cache
                .get(&candidate.cwd)
                .map(|entry| entry.targets.clone())
            {
                state::apply_project_discovered_targets(s, &candidate.project_id, targets);
            }
        }
        let mut dispatch = false;
        let mut reset_retries = true;
        match cache_state {
            Some((true, _, _, _, _)) => {}
            Some((false, Some(next_retry_at), _, _, _)) => {
                if now >= next_retry_at {
                    dispatch = true;
                    reset_retries = false;
                } else {
                    let remaining = next_retry_at.saturating_duration_since(now);
                    wake_after = Some(match wake_after {
                        Some(current) => current.min(remaining),
                        None => remaining,
                    });
                }
            }
            Some((false, None, fetched_at, failures, refetch_pending)) => {
                let fresh = fetched_at.is_some_and(|fetched_at| {
                    now.saturating_duration_since(fetched_at)
                        < state::PROJECT_DISCOVERY_STALE_AFTER
                });
                let needs_fetch = refetch_pending
                    || (candidate.new_mount && !fresh)
                    || (fetched_at.is_none()
                        && failures <= state::PROJECT_DISCOVERY_RETRY_LIMIT);
                if needs_fetch {
                    dispatch = true;
                }
            }
            None => dispatch = true,
        }
        if dispatch {
            state::begin_project_discovery_request(s, &candidate.cwd, reset_retries);
            if !requests.contains(&candidate.cwd) {
                requests.push(candidate.cwd.clone());
            }
        }
        s.project_discovery_requested
            .insert(candidate.project_id, candidate.cwd);
    }
    (requests, wake_after)
}

#[cfg(test)]
fn project_run_discovery_poll(s: &mut ShellState) -> Vec<String> {
    project_run_discovery_poll_at(s, std::time::Instant::now()).0
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ProjectLocalServersPollAction {
    Idle,
    FetchOnce,
    FetchAndPoll,
    Wait(f64),
}

fn sidebar_local_servers_poll_action(
    s: &mut ShellState,
    clock: f64,
) -> ProjectLocalServersPollAction {
    let has_active_project_run = !s.dev_servers.is_empty();
    let has_projects = s.project_run_discovery_enabled
        && !project_run_runnable_projects(s).is_empty();
    let enabled = has_projects || has_active_project_run;
    if !enabled {
        s.local_servers_refresh_due_clock = 0.0;
        s.local_servers_initial_fetch_done = false;
        return ProjectLocalServersPollAction::Idle;
    }
    if !has_active_project_run {
        s.local_servers_refresh_due_clock = 0.0;
        if s.local_servers_initial_fetch_done {
            return ProjectLocalServersPollAction::Idle;
        }
        s.local_servers_initial_fetch_done = true;
        return ProjectLocalServersPollAction::FetchOnce;
    }
    s.local_servers_initial_fetch_done = true;
    if s.local_servers_refresh_due_clock <= 0.0 || clock >= s.local_servers_refresh_due_clock {
        s.local_servers_refresh_due_clock = clock + 10.0;
        ProjectLocalServersPollAction::FetchAndPoll
    } else {
        ProjectLocalServersPollAction::Wait((s.local_servers_refresh_due_clock - clock).max(0.01))
    }
}

pub(super) fn project_dev_servers_poll(s: &mut ShellState, clock: f64, tx: &mut rune::Tx) -> bool {
    let before_due = s.local_servers_refresh_due_clock;
    let before_initial = s.local_servers_initial_fetch_done;
    let action = sidebar_local_servers_poll_action(s, clock);
    match action {
        ProjectLocalServersPollAction::Idle => {
            before_due != s.local_servers_refresh_due_clock
                || before_initial != s.local_servers_initial_fetch_done
        }
        ProjectLocalServersPollAction::FetchOnce => {
            crate::commands::send(crate::commands::ShellCommand::FetchLocalServers);
            true
        }
        ProjectLocalServersPollAction::FetchAndPoll => {
            crate::commands::send(crate::commands::ShellCommand::FetchLocalServers);
            tx.wake_after(std::time::Duration::from_secs_f64(10.0));
            false
        }
        ProjectLocalServersPollAction::Wait(seconds) => {
            tx.wake_after(std::time::Duration::from_secs_f64(seconds));
            false
        }
    }
}

#[cfg(test)]
mod project_bulk_archive_entry_tests;
