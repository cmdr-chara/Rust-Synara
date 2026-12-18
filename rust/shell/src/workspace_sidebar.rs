use crate::{
    Color, El, Kit, ShellState, TextEdit, col, display_font, el, motion,
    platform_shortcut_label, provider_glyph, rail_icons, row, space, state, text, type_,
};
use crate::palette::open_sidebar_palette;
use crate::plugin_library::plugin_library_preferred_provider;
use crate::settings::open_settings_surface;

pub(crate) mod order;
pub(crate) mod usage;

// upstream sidebar thread card: star + bold title, then a muted subtitle line
// (message preview and project name); compact 2-row card, radius 8.
pub(super) fn thread_sidebar_visible(t: &state::ThreadRow) -> bool {
    t.sidechat_source_thread_id.is_empty()
        && t.archived_at.is_empty()
        && t.deleted_at.is_empty()
}

/// The provider CLI kind detected in any of the thread's terminals, upstream
/// terminal identity: a branded icon replaces the generic terminal glyph once
/// the backend attributes the terminal to codex/claude/antigravity.
fn thread_terminal_cli_kind<'a>(s: &'a ShellState, thread_id: &str) -> Option<&'a str> {
    let prefix = format!("{thread_id}:");
    s.terminal_cli_kind
        .iter()
        .find(|(key, _)| key.starts_with(&prefix))
        .map(|(_, kind)| kind.as_str())
}

/// Upstream terminal visual state for a thread row: the most urgent agent
/// state across the thread's terminals wins — attention (permission request)
/// over review (agent finished) over plain running — falling back to whether
/// any terminal has a running subprocess at all.
fn thread_terminal_activity(s: &ShellState, thread_id: &str) -> (bool, Option<String>) {
    let prefix = format!("{thread_id}:");
    let running = s
        .terminal_activity_running
        .iter()
        .any(|key| key.starts_with(&prefix));
    let mut agent: Option<String> = None;
    for (key, state) in &s.terminal_activity_agent {
        if !key.starts_with(&prefix) {
            continue;
        }
        agent = match (agent.as_deref(), state.as_str()) {
            (_, "attention") => Some("attention".to_string()),
            (Some("attention"), _) => Some("attention".to_string()),
            (None, "review") => Some("review".to_string()),
            (Some("review"), _) => Some("review".to_string()),
            (current, "running") => current.map(str::to_string).or_else(|| Some("running".to_string())),
            (current, _) => current.map(str::to_string),
        };
    }
    (running, agent)
}

/// Upstream `TerminalActivityIndicator` colors: attention is amber, review is
/// emerald, and plain running keeps the teal activity accent.
fn terminal_activity_color(agent_state: Option<&str>) -> Color {
    match agent_state {
        Some("attention") => crate::theme::c("#f59e0b"),
        Some("review") => crate::theme::c("#10b981"),
        _ => crate::theme::c("#14b8a6"),
    }
}

fn thread_card(s: &ShellState, t: &state::ThreadRow, _project: String, selected: bool, tid: String, k: &Kit, _kbd: usize, density: usize, terminal_entry: bool, terminal_activity: (bool, Option<String>, Option<String>)) -> El {
    // upstream renderThreadRow: a 28px row — provider avatar (size-3) in the
    // leading glyph gutter, truncate-fade title, then the trailing cluster:
    // status slot (w-[15px]) with a 7px accent dot for a completed unread
    // turn and a spinner-ish dot while running.
    let density_scale = crate::type_scale::ui_density_scale(density);
    let running = matches!(t.turn_status.as_str(), "running" | "in-progress" | "inProgress" | "streaming" | "started");
    let unread_done = crate::thread_actions::unread(s, t) && !selected;
    let tid2 = tid.clone();
    let menu_id = tid.clone();
    motion::interactive_row(
        row().key(format!("thread-{}", t.id))
            .role("button")
            .label(t.title.clone())
            .grow(1.0)
            .min_w(0.0)
            .h(28.0 * density_scale)
            .px(8.0)
            .gap(8.0 * density_scale)
            .items_center()
            .radius(8.0)
            .fill(if selected { k.c.layer_02 } else { Color::TRANSPARENT })
            .child(if terminal_entry {
                match terminal_activity.2.as_deref() {
                    Some(kind) => rune::icon(provider_glyph(kind), 12.0)
                        .color(if terminal_activity.0 || matches!(terminal_activity.1.as_deref(), Some("attention") | Some("review")) { terminal_activity_color(terminal_activity.1.as_deref()) } else { k.c.text_muted })
                        .into(),
                    None => rune::icon(&rune_theme_opencode::icons::TERMINAL, 12.0)
                        .color(if terminal_activity.0 || matches!(terminal_activity.1.as_deref(), Some("attention") | Some("review")) { terminal_activity_color(terminal_activity.1.as_deref()) } else { k.c.text_muted })
                        .into(),
                }
            } else {
                rune::icon(provider_glyph(&t.provider), 12.0)
                    .color(k.c.text_muted)
                    .into()
            })
            .child(
                el().key(format!("tt-{}", t.id)).min_w(0.0).shrink().child(
                    text(t.title.clone())
                        .font(type_::body())
                        .color(k.c.text_base)
                        .truncate(),
                ),
            )
            .child(if (terminal_activity.0 || matches!(terminal_activity.1.as_deref(), Some("attention") | Some("review"))) && !terminal_entry {
                match terminal_activity.2.as_deref() {
                    Some(kind) => rune::icon(provider_glyph(kind), 10.0)
                        .color(terminal_activity_color(terminal_activity.1.as_deref()))
                        .into(),
                    None => rune::icon(&rune_theme_opencode::icons::TERMINAL, 10.0)
                        .color(terminal_activity_color(terminal_activity.1.as_deref()))
                        .into(),
                }
            } else {
                el().key(format!("tta-{}", t.id)).w(0.0).into()
            })
            .child(if t.pinned && !_project.is_empty() {
                text(format!(" {}", _project))
                    .font(type_::body())
                    .color(k.c.text_faint)
                    .into()
            } else {
                el().key(format!("tps-{}", t.id)).w(0.0).into()
            })
            .child(el().key(format!("tsp-{}", t.id)).grow(1.0))
            .child(if t.has_fork {
                rune::icon(&rune_theme_opencode::icons::BRANCH, 11.0).color(crate::theme::c("#10b981")).into()
            } else if t.has_handoff {
                rune::icon(&rune_theme_opencode::icons::BRANCH, 11.0).color(k.c.text_faint).into()
            } else if t.has_worktree {
                rune::icon(&rune_theme_opencode::icons::FOLDER, 10.0).color(k.c.text_faint).into()
            } else {
                el().key(format!("tmc-{}", t.id)).w(0.0).into()
            })
            .child(if t.has_pr {
                rune::icon(&rune_theme_opencode::icons::FORK, 11.0).color(k.c.text_faint).into()
            } else {
                el().key(format!("tpr-{}", t.id)).w(0.0).into()
            })
            .child(
                el().key(format!("tstatus-{}", t.id)).w(15.0).center().child(
                    if running {
                        motion::spin_stepped(
                            el().key(format!("trun-{}", t.id))
                                .size(12.0, 12.0)
                                .center()
                                .child(
                                    rune::icon(&crate::central_icons::CI_LOADING_CIRCLE, 11.0)
                                        .color(crate::theme::c("#0ea5e9")),
                                ),
                        )
                    } else if t.snoozed_until.is_some() {
                        rune::icon(&crate::central_icons::CI_CLOCK, 12.).color(k.c.text_muted).into()
                    } else if unread_done {
                        el().key(format!("tdot-{}", t.id)).role("image").label(format!("Unread {}",t.title))
                            .size(7.0, 7.0)
                            .radius(3.5)
                            .fill(crate::theme::c("#f2612d"))
                            .into()
                    } else {
                        el().key(format!("thread-actions-{}", t.id))
                            .role("button").label(format!("Actions for {}", t.title))
                            .size(15., 20.).center().radius(4.).hover_fill(k.c.layer_02)
                            .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_DOTS, 12.).color(k.c.text_muted))
                            .on_press_tx(move |s: &mut ShellState, tx| {
                                let (x, y) = tx.press_point().map_or((180., 100.), |p| (p.window_x, p.window_y));
                                s.thread_menu = Some((menu_id.clone(), x, y));
                                s.thread_menu_delete_confirm = None;
                                s.project_menu = None;
                            }).into()
                    },
                ),
            ),
        k.c.layer_02,
    )
    .on_press_tx(move |s: &mut ShellState, tx| {
        crate::commands::open_thread(s, tid.clone(), tx);
    })
    .pointer_buttons([rune::PointerButton::Secondary])
    .on_secondary_press(move |s: &mut ShellState, press, _tx| {
        s.thread_menu = Some((tid2.clone(), press.x, press.y));
        s.thread_menu_delete_confirm = None;
        s.project_menu = None;
    })
    .into()
}

fn open_project_draft(s: &mut ShellState, id: String) {
    crate::open_new_chat_landing(s);
    let key = s.active_space_id.clone().unwrap_or_default();
    s.space_threads.remove(&key);
    s.space_projects.insert(key, id.clone());
    s.draft_project_id = Some(id);
    crate::preferences::save_navigation(s);
}

fn select_space(s: &mut ShellState, space: Option<String>, tx: &mut rune::Tx) {
    s.sidebar_mode = "home".into();
    s.more_menu_open = false;
    s.sidebar_hidden = false;
    s.sidebar_surface_menu_open = false;
    if s.active_space_id == space {
        return;
    }
    let key = space.clone().unwrap_or_default();
    s.active_space_id = space;
    s.sidebar_search_input = TextEdit::default();
    let project_in_space = |id: &str| s.projects.iter()
        .any(|p| p.id == id && p.kind == "project" && s.project_in_space(p));
    let project = s.space_projects.get(&key).filter(|id| project_in_space(id)).cloned();
    let available = s.threads.iter().filter(|t| {
        thread_sidebar_visible(t) && t.snoozed_until.is_none() && project_in_space(&t.project_id)
    });
    let remembered = available.clone().find(|t| Some(&t.id) == s.space_threads.get(&key));
    let target = remembered.or_else(|| {
        if project.is_some() { None } else { available.max_by_key(|t| &t.updated_at) }
    }).map(|t| t.id.clone());
    crate::open_new_chat_landing(s);
    s.draft_project_id = project;
    if let Some(id) = target {
        crate::commands::open_thread(s, id, tx);
    }
    crate::preferences::save_navigation(s);
}

pub(super) fn space_command(s: &mut ShellState, command: &str, tx: &mut rune::Tx) -> bool {
    if matches!(s.surface.as_str(), "settings" | "hubs") {
        return false;
    }
    let count = s.spaces.len() + 1;
    let current = s.spaces.iter().position(|(id, _)| Some(id) == s.active_space_id.as_ref())
        .map_or(0, |i| i + 1);
    let target = match command {
        "space.previous" => (current + count - 1) % count,
        "space.next" => (current + 1) % count,
        _ => {
            let Some(n) = command.strip_prefix("space.jump.").and_then(|n| n.parse::<usize>().ok())
                .filter(|n| (1..=count.min(9)).contains(n)) else { return false };
            n - 1
        }
    };
    let space = target.checked_sub(1).map(|i| s.spaces[i].0.clone());
    select_space(s, space, tx);
    true
}

fn spaces_sidebar(s: &ShellState, k: &Kit) -> El {
    let mut list = col().key("sidebar-spaces-list").gap(1.0).px(8.0).py(4.0)
        .grow(1.0).min_h(0.).scroll(rune::ScrollSpec::default());
    let spaces = std::iter::once((None, "Void"))
        .chain(s.spaces.iter().map(|(id, name)| (Some(id), name.as_str())));
    for (space, name) in spaces {
        let target = space.cloned();
        let key = space.map_or("void", String::as_str);
        list = list.child(
            row().key(format!("spaces-{key}-header"))
                .role("button")
                .label(format!("Switch to {name}"))
                .w_full().px(8.).h(28.).gap(6.).radius(8.).items_center()
                .fill(if s.active_space_id == target { k.c.layer_02 } else { Color::TRANSPARENT })
                .hover_fill(k.c.layer_01)
                .child(rune::icon(&rune_theme_opencode::icons::FOLDER, 11.).color(k.c.text_muted))
                .child(text(name.to_owned()).font(type_::body()).color(k.c.text_base).truncate())
                .on_press_tx(move |s: &mut ShellState, tx| select_space(s, target.clone(), tx)),
        );
        for project in s.projects.iter().filter(|p| p.kind == "project" && p.space_id.as_ref() == space) {
            let pid = project.id.clone();
            let target = space.cloned();
            list = list.child(
                row().key(format!("space-proj-row-{pid}")).role("button")
                    .label(project.name.clone()).w_full().pl(24.).h(28.).items_center()
                    .child(text(project.name.clone()).font(type_::body()).color(k.c.text_muted).truncate())
                    .on_press(move |s: &mut ShellState| {
                        s.active_space_id = target.clone();
                        s.sidebar_mode = "home".into();
                        s.sidebar_search_input = TextEdit::default();
                        open_project_draft(s, pid.clone());
                        s.collapsed_projects.retain(|id| id != &pid);
                    }),
            );
            for thread in s.threads.iter().filter(|t| t.project_id == project.id && thread_sidebar_visible(t)) {
                let activity = thread_terminal_activity(s, &thread.id);
                let terminal = s.terminal_workspace_for(&thread.id).entry_point == "terminal";
                list = list.child(el().key(format!("space-thread-pad-{}", thread.id)).pl(28.)
                    .child(thread_card(s, thread, project.name.clone(), s.selected_thread.as_ref() == Some(&thread.id),
                        thread.id.clone(), k, 10, s.appearance_density, terminal,
                        (activity.0, activity.1, thread_terminal_cli_kind(s, &thread.id).map(str::to_string)))));
            }
        }
    }
    let mut panel = col().key("sidebar")
        .w_full()
        .h_full();
    let sidebar_bg = crate::theme::of(s.ui_dark_theme()).sidebar;
    if !translucent_sidebar_on(s) {
        panel = panel.fill(sidebar_bg);
    }
    let panel = panel
        .child(
            row().key("sidebar-header-spaces")
                .padding(space::S3)
                .gap(4.0)
                .items_center()
                .child(
                    text("Spaces".to_string()).font(display_font(17.0)).color(k.c.text_base),
                ),
        )
        .child(
            el().key("sidebar-spaces-scroll").grow(1.0).child(list),
        )
        .into();
    if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("sidebar-vibrant", crate::SIDEBAR_WIDTH, s.ui_dark_theme(), [0.0; 4], panel)
    } else {
        el().key("sidebar-wrap").w(crate::SIDEBAR_WIDTH).h_full().child(panel)
    }
}

pub(super) fn sidebar(s: &ShellState, k: &Kit) -> El {
    if s.sidebar_mode == "hubs" && crate::hubs::enabled(s) {
        return crate::hubs::sidebar(s, k);
    }
    let density_scale = crate::type_scale::ui_density_scale(s.appearance_density);
    // upstream: threads grouped under their project header rows — unless the
    // spaces rail lens is active, which groups projects under space headers.
    if s.sidebar_mode == "spaces" {
        return spaces_sidebar(s, k);
    }
    let mut list = col().key("sidebar-list")
        .on_hover_change(order::hover)
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .gap(2.0)
        .px(6.0)
        .pt(16.0)
        .pb(4.0);
    // upstream: "Projects" caption row with sort+add icons, then project rows or
    // the centered muted empty line; then the collapsible "Chats ›" section with
    // a flat thread list.
    let threads = order::threads(s);
    let sidebar_projects = order::projects(s, &threads);
    let sorting = s.general.menu == Some(crate::general::Menu::SidebarOrder);
    let all_collapsed = !sidebar_projects.is_empty()
        && sidebar_projects.iter().all(|p| s.collapsed_projects.contains(&p.id));
    let all_proj_ids: Vec<String> = sidebar_projects.iter().map(|p| p.id.clone()).collect();
    list = list.child(
        row().key("projects-header")
            .w_full()
            .px(8.0)
            .h(28.0 * density_scale)
            .gap(4.0)
            .items_center()
            .child(
                text("Projects")
                    .font(type_::body())
                    .color(k.c.text_muted),
            )
            .child(el().key("proj-h-spacer").grow(1.0))
            .child(
                el().key("proj-h-collapse")
                    .role("button")
                    .label("Collapse all projects")
                    .px(4.0)
                    .py(3.0)
                    .radius(5.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 11.0)
                            .color(k.c.text_faint),
                    )
                    .on_press(move |s: &mut ShellState| {
                        if all_collapsed {
                            s.collapsed_projects.clear();
                        } else {
                            s.collapsed_projects = all_proj_ids.clone();
                        }
                    }),
            )
            .child(
                el().key("proj-h-sort")
                    .role("button")
                    .label("Sort projects")
                    .px(4.0)
                    .py(3.0)
                    .radius(5.0)
                    .fill(if sorting { k.c.layer_02 } else { Color::TRANSPARENT })
                    .hover_fill(k.c.layer_02)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::OUTLINE_SLIDERS, 11.0)
                            .color(if sorting { k.c.text_base } else { k.c.text_faint }),
                    )
                    .on_press(|s: &mut ShellState| {
                        s.general.menu = Some(crate::general::Menu::SidebarOrder);
                    }),
            )
            .child(
                el().key("proj-h-add")
                    .role("button")
                    .label("Add project")
                    .px(4.0)
                    .py(3.0)
                    .radius(5.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        rune::icon(&rune_theme_opencode::icons::PLUS, 11.0)
                            .color(k.c.text_faint),
                    )
                    .on_press_tx(|_s: &mut ShellState, tx| {
                        crate::commands::open_project_folder_dialog(tx);
                    }),
            ),
    );
    if sidebar_projects.is_empty() {
        list = list.child(
            row().key("projects-empty")
                .w_full()
                .mt(2.0)
                .pt(16.0)
                .justify_center()
                .child(
                    text("No projects yet")
                        .font(type_::body())
                        .color(k.c.text_muted),
                ),
        );
    } else {
        for p in &sidebar_projects {
            let pid = p.id.clone();
            let pid_menu = p.id.clone();
            let pid_pin = p.id.clone();
            let pid_cr = p.id.clone();
            let pid_term = p.id.clone();
            let pid_new = p.id.clone();
            let drop_target = p.id.clone();
            let is_collapsed = s.collapsed_projects.contains(&p.id);
            let pin_key = format!("project:{}", p.id);
            let is_pinned_rail = s.rail_pins.contains(&pin_key);
            list = list.child(
                row().key(format!("proj-row-{}", p.id))
                    .w_full()
                    .h(28.0 * density_scale)
                    .px(6.0)
                    .gap(8.0 * density_scale)
                    .radius(7.0)
                    .hover_fill(k.c.layer_02)
                    .items_center()
                    .pointer_buttons([rune::PointerButton::Secondary])
                    .on_secondary_press(move |s: &mut ShellState, press, _tx| {
                        s.project_menu = Some((pid_menu.clone(), press.x, press.y));
                        s.project_menu_space_open = false;
                        s.thread_menu = None;
                        s.thread_menu_delete_confirm = None;
                    })
                    .child(
                        row().key(format!("proj-toggle-{}", p.id))
                            .on_drag_payload({
                                let source = p.id.clone();
                                move |s: &ShellState| (s.general.project_order == "manual")
                                    .then(|| rune::DragPayload::new(order::DragProject(source.clone())))
                            })
                            .on_payload_drop_as(move |s: &mut ShellState, from: &order::DragProject, _, _| {
                                order::move_project(s, &from.0, &drop_target)
                            })
                            .role("button")
                            .label(format!("Toggle {}", p.name))
                            .grow(1.0)
                            .gap(8.0 * density_scale)
                            .items_center()
                            .child(
                                rune::icon(&rune_theme_opencode::icons::FOLDER, 12.0)
                                    .color(k.c.text_muted),
                            )
                            .child(
                                text(p.name.clone())
                                    .font(type_::body())
                                    .color(k.c.text_base),
                            )
                            .on_press(move |s: &mut ShellState| {
                                if let Some(pos) = s.collapsed_projects.iter().position(|x| x == &pid) {
                                    s.collapsed_projects.remove(pos);
                                } else {
                                    s.collapsed_projects.push(pid.clone());
                                }
                            }),
                    )
                    .child(
                        el().key(format!("proj-pin-{}", p.id))
                            .role("button")
                            .label(format!("Pin {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                text(if is_pinned_rail { "★" } else { "☆" })
                                    .font(type_::mono_caption())
                                    .color(if is_pinned_rail { crate::theme::c("#0169cc") } else { k.c.text_faint }),
                            )
                            .on_press(move |s: &mut ShellState| {
                                let pk = format!("project:{pid_pin}");
                                if let Some(pos) = s.rail_pins.iter().position(|x| x == &pk) {
                                    s.rail_pins.remove(pos);
                                } else {
                                    s.rail_pins.push(pk);
                                }
                                crate::preferences::save_navigation(s);
                            }),
                    )
                    .child(
                        el().key(format!("proj-cr-{}", p.id))
                            .role("button")
                            .label(format!("Open code review for {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                rune::icon(&rail_icons::RAIL_CODEREVIEW, 11.0)
                                    .color(k.c.text_faint),
                            )
                            .on_press(move |s: &mut ShellState| {
                                let _ = &pid_cr;
                                s.surface = "codereview".into();
                                crate::commands::send(crate::commands::ShellCommand::FetchCodeReview);
                            }),
                    )
                    .child(
                        el().key(format!("proj-term-{}", p.id))
                            .role("button")
                            .label(format!("Create new terminal thread in {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                text(">_")
                                    .font(type_::mono_caption())
                                    .color(k.c.text_faint),
                            )
                            .on_press(move |s: &mut ShellState| {
                                s.surface = "chat".into();
                                crate::commands::send(crate::commands::ShellCommand::NewTerminalThread(
                                    pid_term.clone(),
                                ));
                            }),
                    )
                    .child(
                        el().key(format!("proj-new-{}", p.id))
                            .role("button")
                            .label(format!("Create new thread in {}", p.name))
                            .px(3.0)
                            .py(2.0)
                            .radius(4.0)
                            .hover_fill(k.c.layer_01)
                            .child(
                                rune::icon(&rune_theme_opencode::icons::PLUS, 11.0)
                                    .color(k.c.text_faint),
                            )
                            .on_press(move |s: &mut ShellState| {
                                open_project_draft(s, pid_new.clone());
                            }),
                    ),
            );
            // upstream: project threads nest under the project row in the
            // 32px glyph gutter (pl-8).
            if is_collapsed {
                continue;
            }
            let q = s.sidebar_search_input.text.trim().to_ascii_lowercase();
            for t in threads.iter().copied().filter(|t| {
                t.project_id == p.id
                    && !t.pinned
                    && (q.is_empty()
                        || t.title.to_ascii_lowercase().contains(&q)
                        || t.preview.to_ascii_lowercase().contains(&q))
            }) {
                let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
                let tid = t.id.clone();
                list = list.child(
                    row().key(format!("pnest-{}", t.id))
                        .w_full()
                        .pl(18.0)
                        .child(thread_card(s, t, p.name.clone(), selected, tid, k, 0, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", {
            let activity = thread_terminal_activity(s, &t.id);
            (activity.0, activity.1, thread_terminal_cli_kind(s, &t.id).map(str::to_string))
        })),
                );
            }
        }
    }
    // upstream: pinned threads surface in their own "Pinned" section above Chats.
    let q_pin = s.sidebar_search_input.text.trim().to_ascii_lowercase();
    let pinned: Vec<&state::ThreadRow> = threads.iter().copied().filter(|t| {
        t.pinned
            && s.thread_in_space(t)
            && (q_pin.is_empty()
                || t.title.to_ascii_lowercase().contains(&q_pin)
                || t.preview.to_ascii_lowercase().contains(&q_pin))
    }).collect();
    if !pinned.is_empty() {
        list = list.child(
            row().key("pinned-header")
                .w_full()
                .px(8.0)
                .py(5.0)
                .child(
                    text("Pinned")
                        .font(type_::body())
                        .color(k.c.text_muted),
                ),
        );
        for t in &pinned {
            let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
            let tid = t.id.clone();
            let proj = s
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            list = list.child(thread_card(s, t, proj, selected, tid, k, 0, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", {
            let activity = thread_terminal_activity(s, &t.id);
            (activity.0, activity.1, thread_terminal_cli_kind(s, &t.id).map(str::to_string))
        }));
        }
    }
    let show_chats = s.settings_toggles.get("layout-sect-chats") != Some(&false);
    let chats_open = show_chats && s.sidebar_chats_open;
    list = list.children(show_chats.then(||
        row().key("chats-header")
            .role("button")
            .label(if chats_open { "Collapse chats" } else { "Expand chats" })
            .w_full()
            .px(8.0)
            .mt(8.0)
            .h(28.0 * density_scale)
            .gap(4.0)
            .items_center()
            .child(
                text("Chats")
                    .font(type_::body())
                    .color(k.c.text_muted),
            )
            .child(
                motion::disclosure_chevron(
                    el().key("chats-chevron")
                        .size(12.0, 12.0)
                        .center()
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CHEVRON_RIGHT, 9.0)
                                .color(k.c.text_faint),
                        ),
                    chats_open,
                ),
            )
            .on_press(|s: &mut ShellState| {
                s.sidebar_chats_open = !s.sidebar_chats_open;
            })
    ));
    let mut kbd_index = 0usize;
    if chats_open {
        if s.threads.is_empty() {
            list = list.child(
                row().key("chats-empty")
                    .w_full()
                    .px(8.0)
                    .py(8.0)
                    .justify_center()
                    .child(
                        text("No chats yet")
                            .font(type_::body())
                            .color(k.c.text_faint),
                    ),
            );
        }
        for t in threads.iter().copied().filter(|t| !t.pinned && (t.project_id.is_empty() || !s.projects.iter().any(|p| p.id == t.project_id && p.kind != "chat"))) {
            let selected = s.selected_thread.as_deref() == Some(t.id.as_str());
            let tid = t.id.clone();
            let proj = s
                .projects
                .iter()
                .find(|p| p.id == t.project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            kbd_index += 1;
            list = list.child(thread_card(s, t, proj, selected, tid, k, kbd_index, s.appearance_density, s.terminal_workspace_for(&t.id).entry_point == "terminal", {
            let activity = thread_terminal_activity(s, &t.id);
            (activity.0, activity.1, thread_terminal_cli_kind(s, &t.id).map(str::to_string))
        }));
        }
    }
    let mut snoozed: Vec<_> = s.threads.iter().filter(|t| {
        t.snoozed_until.is_some() && thread_sidebar_visible(t) && s.thread_in_space(t)
            && (q_pin.is_empty() || t.title.to_ascii_lowercase().contains(&q_pin))
    }).collect();
    snoozed.sort_by_key(|t| t.snoozed_until);
    if !snoozed.is_empty() {
        list = list.child(text("Snoozed").font(type_::ui_sm()).color(k.c.text_muted));
        for t in snoozed {
            let activity = thread_terminal_activity(s, &t.id);
            list = list.child(row().key(format!("snoozed-{}", t.id)).w_full().items_center()
                .child(thread_card(s, t, String::new(), s.selected_thread.as_ref() == Some(&t.id),
                    t.id.clone(), k, 0, s.appearance_density, false, (activity.0, activity.1, None)))
                .child(text(t.snoozed_until.unwrap().format("%a %H:%M").to_string())
                    .font(type_::ui_sm()).color(k.c.text_muted)));
        }
    }
    let theme = crate::theme::of(s.ui_dark_theme());
    let sidebar_icon_muted = theme.faint;
    let space_label = s.spaces.iter().find(|(id, _)| Some(id) == s.active_space_id.as_ref())
        .map_or("Synara", |(_, name)| name.as_str());
    let mut panel = col().key("sidebar")
        .w(crate::SIDEBAR_WIDTH)
        .h_full()
        .corners([13.0, 0.0, 0.0, 13.0])
        .border_sides([1.0, 1.0, 0.0, 1.0], k.c.border_base);
    if !translucent_sidebar_on(s) {
        panel = panel.fill(theme.sidebar);
    }
    let panel_el = panel
        .child(
            row().key("sidebar-header")
                .pl(6.0)
                .pr(10.0)
                .pt(6.0)
                .pb(8.0)
                .gap(6.0)
                .items_center()
                .child(
                    row().key("sh-surface-btn")
                        .role("button")
                        .label("Switch sidebar surface")
                        .gap(6.0)
                        .px(10.0)
                        .h(32.0)
                        .radius(10.0)
                        .items_center()
                        .hover_fill(k.c.layer_01)
                        .child(text(space_label.to_owned()).truncate().font(display_font(17.0).lh(25.5)).color(k.c.text_base))
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 10.0)
                                .color(sidebar_icon_muted),
                        )
                        .on_press(|s: &mut ShellState| {
                            s.sidebar_surface_menu_open = !s.sidebar_surface_menu_open;
                        }),
                )
                .child(el().key("sh-spacer").grow(1.0))
                .child(
                    el().key("sh-search-btn")
                        .role("button")
                        .label("Search threads")
                        .size(24.0, 24.0)
                        .center()
                        .radius(6.0)
                        .hover_fill(k.c.layer_01)
                        .child(
                            rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 15.0)
                                .color(if s.sidebar_palette_open { k.c.text_base } else { sidebar_icon_muted }),
                        )
                        .on_press(|s: &mut ShellState| {
                            open_sidebar_palette(s);
                        }),
                )
                .child(
                    el().key("sh-inbox-btn")
                        .role("button")
                        .label("Open inbox from sidebar")
                        .size(24.0, 24.0)
                        .center()
                        .radius(6.0)
                        .child(
                            rune::icon(&crate::central_icons::CI_NOTES, 15.0)
                                .color(sidebar_icon_muted),
                        )
                        .on_press(|s: &mut ShellState| open_rail_item(s, "inbox")),
                ),
        )
        .child(
            row().key("new-thread-row")
                .role("button")
                .label("New thread")
                .mx(6.0)
                .h(28.0)
                .px(8.0)
                .gap(8.0)
                .radius(8.0)
                .items_center()
                .child(
                    rune::icon(&crate::central_icons::CI_COMPOSE_PENCIL, 15.0).color(k.c.text_base),
                )
                .child(text("New thread").font(type_::body()).color(k.c.text_base))
                .on_press(|_s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::NewThread);
                }),
        )
        .child(if s.sidebar_search_open {
            row().key("sidebar-search-bar")
                .mx(12.0)
                .mb(6.0)
                .px(8.0)
                .py(5.0)
                .gap(6.0)
                .radius(8.0)
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .items_center()
                .child(
                    rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 12.0)
                        .color(sidebar_icon_muted),
                )
                .child(
                    rune::text_input(&s.sidebar_search_input, type_::body())
                        .key("sidebar-search-input")
                        .grow(1.0)
                        .placeholder("Filter threads…", k.c.text_faint)
                        .color(k.c.text_base)
                        .on_edit(|s: &mut ShellState| &mut s.sidebar_search_input),
                )
                .child(if !s.sidebar_search_input.text.is_empty() {
                    el().key("sidebar-search-clear")
                        .role("button")
                        .label("Clear search")
                        .px(4.0)
                        .child(text("\u{00d7}").font(type_::body()).color(k.c.text_muted))
                        .on_press(|s: &mut ShellState| {
                            s.sidebar_search_input = rune::TextEdit::default();
                        })
                } else {
                    el().key("sidebar-search-clear-empty").w(0.0)
                })
                .into()
        } else {
            el().key("sidebar-search-closed").h(0.0)
        })
        .child(list);
    if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("sidebar-vibrant", crate::SIDEBAR_WIDTH, s.ui_dark_theme(), [0.0; 4], panel_el)
    } else {
        panel_el
    }
}

// Hidden destinations remain available under More and join the rail while active.
const RAIL_ITEMS: &[(&str, &str, &rune::Icon, bool)] = &[
    ("chat", "Home", &rail_icons::RAIL_HOME, true),
    ("inbox", "Inbox", &rail_icons::RAIL_INBOX, true),
    ("design", "Synara Design", &rail_icons::RAIL_CANVAS, true),
    ("spaces", "Spaces", &rail_icons::RAIL_SPACES, false),
    ("tasks", "Tasks", &rail_icons::RAIL_TASKS, false),
    ("codereview", "Code review", &rail_icons::RAIL_CODEREVIEW, false),
    ("automations", "Automations", &rail_icons::RAIL_AUTOMATIONS, false),
    ("hubs", "Hubs", &rail_icons::RAIL_HUBS, false),
    ("synbot", "Mates", &rail_icons::RAIL_MATES, true),
    ("more", "More", &rail_icons::RAIL_MORE, true),
];

pub(super) fn open_rail_item(s: &mut ShellState, surface: &str) {
    use crate::commands::{send, ShellCommand};
    s.env_panel_open = false;
    s.account_popover_open = false;
    s.help_menu_open = false;
    s.more_menu_open = surface == "more" && !s.more_menu_open;
    if surface != "more" {
        s.compact_rail_open = false;
    }
    match surface {
        "more" => return,
        "hubs" => {
            if crate::hubs::enabled(s) {
                s.surface = "hubs".into();
                s.sidebar_mode = "hubs".into();
                s.sidebar_hidden = false;
                crate::hubs::refresh(s, true);
            }
            return;
        }
        "spaces" => {
            s.sidebar_mode = if s.sidebar_mode == "spaces" { "home".into() } else { "spaces".into() };
            s.sidebar_hidden = false;
            s.surface = "chat".into();
            return;
        }
        "tasks" => {
            s.kanban_project_id = None;
            send(ShellCommand::FetchTodos);
        }
        "inbox" => {
            send(ShellCommand::FetchRecap);
            send(ShellCommand::FetchTodos);
            send(ShellCommand::FetchCodeReview);
            send(ShellCommand::FetchAutomations);
        }
        "synbot" => send(ShellCommand::FetchRecap),
        "automations" => send(ShellCommand::FetchAutomations),
        "codereview" => send(ShellCommand::FetchCodeReview),
        _ => {}
    }
    s.sidebar_mode = "home".into();
    s.surface = surface.into();
}

pub(super) fn rail(s: &ShellState, k: &Kit) -> El {
    let theme = crate::theme::of(s.ui_dark_theme());
    let pill_bg = crate::theme::c(if s.ui_dark_theme() { "#232323" } else { "#f0f0f0" });
    let mut strip = col().key("rail")
        .w(crate::RAIL_WIDTH)
        .h_full()
        .pt(10.0)
        .pb(10.0)
        .gap(6.0)
        .items_center();
    if !translucent_sidebar_on(s) {
        strip = strip.fill(theme.chrome);
    }
    let active_surface = if s.surface == "chat" && matches!(s.sidebar_mode.as_str(), "spaces" | "hubs") {
        &s.sidebar_mode
    } else {
        &s.surface
    };
    let mut shortcuts = col().key("rail-shortcuts")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .items_center()
        .gap(6.0)
        .scroll(rune::ScrollSpec::default());
    for &(surface, label, icon, visible) in RAIL_ITEMS {
        let active = active_surface == surface || (surface == "more" && s.more_menu_open);
        if !visible && !active {
            continue;
        }
        shortcuts = shortcuts.child(
            el().key(format!("rail-{surface}"))
                .role("button")
                .label(label)
                .size(36.0, 36.0)
                .center()
                .radius(10.0)
                .fill(if active { pill_bg } else { Color::TRANSPARENT })
                .hover_fill(pill_bg)
                .hover_motion(motion::hover_in(), motion::hover_out())
                .press_scale(0.95)
                .press_motion(motion::press_in(), motion::press_out())
                .child(rune::icon(icon, 20.0).color(if active { k.c.text_base } else { theme.faint }))
                .child(if surface == "automations" && s.automations.iter().any(|a| a.status == "running") {
                    // upstream: coral activity dot only when an automation is actively running
                    el().key("rail-auto-dot")
                        .pin(None, Some(5.0), Some(5.0), None)
                        .w(5.0)
                        .h(5.0)
                        .radius(9999.0)
                        .fill(crate::theme::c(if s.ui_dark_theme() { "#f2612d" } else { "#c74614" }))
                        .into()
                } else {
                    el().key("rail-no-dot").w(0.0).h(0.0).into()
                })
                .on_press(move |s: &mut ShellState| open_rail_item(s, surface)),
        );
    }
    // upstream: items pinned in the "…" menu join the rail (spaces lens or project entries).
    for pin in s.rail_pins.clone() {
        let (name, space, project) = if let Some(pid) = pin.strip_prefix("project:") {
            let Some(p) = s.projects.iter().find(|p| p.id == pid) else { continue };
            (&p.name, p.space_id.clone(), Some(p.id.clone()))
        } else if let Some(sid) = pin.strip_prefix("space:") {
            let Some((id, name)) = s.spaces.iter().find(|(id, _)| id == sid) else { continue };
            (name, Some(id.clone()), None)
        } else {
            continue;
        };
        let initial = name.chars().next().unwrap_or('?').to_uppercase().to_string();
        shortcuts = shortcuts.child(
            el().key(format!("rail-pin-{pin}")).role("button").label(name.clone())
                .size(36., 36.).center().radius(8.).hover_fill(k.c.layer_01)
                .child(el().key(format!("rail-pin-badge-{pin}")).size(18., 18.).center()
                    .radius(5.).fill(k.c.layer_02)
                    .child(text(initial).font(type_::mono_caption()).color(k.c.text_muted)))
                .on_press_tx(move |s: &mut ShellState, tx| {
                    s.surface = "chat".into();
                    if let Some(id) = &project {
                        s.active_space_id = space.clone();
                        s.sidebar_mode = "home".into();
                        s.sidebar_hidden = false;
                        s.collapsed_projects.retain(|p| p != id);
                        open_project_draft(s, id.clone());
                    } else {
                        select_space(s, space.clone(), tx);
                    }
                }),
        );
    }
    strip = strip.child(shortcuts);
    for account in usage::selected(s) {
        if let Some(ring) = usage::button(s, account, k) {
            strip = strip.child(ring);
        }
    }
    for (id, label, icon) in [
        ("report", "Report a bug", &crate::central_icons::CI_BUG),
        ("help", "Help", &crate::central_icons::CI_QUESTION),
        ("account", "Account", &crate::central_icons::CI_USER),
    ] {
        strip = strip.child(
            el().key(format!("rail-{id}"))
                .role("button")
                .label(label)
                .size(36.0, 36.0)
                .center()
                .radius(10.0)
                .hover_fill(pill_bg)
                .on_press(move |s: &mut ShellState| {
                    s.more_menu_open = false;
                    s.account_popover_open = id == "account" && !s.account_popover_open;
                    s.help_menu_open = id == "help" && !s.help_menu_open;
                    if id == "report" {
                        crate::feedback::open_feedback_dialog(s);
                        s.feedback_category = Some("bug".into());
                    }
                })
                .child(rune::icon(icon, 20.0).color(theme.faint)),
        );
    }
    if translucent_sidebar_on(s) {
        wrap_vibrant_sidebar("rail-vibrant", crate::RAIL_WIDTH, s.ui_dark_theme(), [0.0; 4], strip)
    } else {
        strip
    }
}

pub(super) fn help_menu(k: &Kit) -> El {
    let mut panel = col().key("help-menu")
        .modal(true, |s: &mut ShellState| s.help_menu_open = false)
        .w(256.0)
        .px(4.0)
        .py(4.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base);
    for (section, label) in [
        ("releases", "View release history"),
        ("layout", "Customize sidebar"),
        ("shortcuts", "Keyboard shortcuts"),
        ("feedback", "Send feedback"),
        ("docs", "Docs"),
    ] {
        panel = panel.child(
            row().key(format!("help-{section}"))
                .role("button")
                .label(label)
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    s.help_menu_open = false;
                    match section {
                        "releases" => crate::commands::send(crate::commands::ShellCommand::OpenExternalUrl(
                            "https://github.com/Emanuele-web04/synara/releases".into(),
                        )),
                        "feedback" => crate::feedback::open_feedback_dialog(s),
                        "docs" => crate::commands::send(crate::commands::ShellCommand::OpenExternalUrl(
                            "https://trysynara.com/docs".into(),
                        )),
                        _ => {
                            open_settings_surface(s);
                            s.settings_section = section.into();
                        }
                    }
                }),
        );
    }
    rune_kit::popover::anchored(k, panel, "rail-help", rune_kit::Placement::RightStart, 4.0)
}

pub(super) fn account_popover(s: &ShellState, k: &Kit) -> El {
    if !s.account_popover_open {
        return el().key("account-popover-none");
    }
    let panel = motion::popover_motion(
        col().key("account-popover")
            .w(280.0)
            .radius(12.0)
            .fill(k.c.layer_01.alpha(0.72))
            .border(1.0, k.c.border_base)
            .child(
                col().key("account-popover-head").px(14.0).pt(14.0).pb(10.0).gap(4.0)
                    .child(text("You're in local mode".to_string()).font(type_::body()).color(k.c.text_base))
                    .child(
                        text("Sign in to sync your profile and workspace across devices.".to_string())
                            .w(250.0)
                            .wrap()
                            .font(type_::mono_caption())
                            .color(k.c.text_muted),
                    )
                    .child(
                        el().key("account-signin").role("button").label("Sign in").w_full().mt(8.0).py(7.0).center().radius(8.0)
                            .fill(k.c.text_base)
                            .press_scale(0.98)
                            .press_motion(motion::press_in(), motion::press_out())
                            .child(text("Sign in".to_string()).font(type_::body()).color(k.c.bg_base))
                            .on_press(|s: &mut ShellState| {
                                s.account_popover_open = false;
                                crate::commands::send(crate::commands::ShellCommand::SignInSso("google".to_string()));
                            }),
                    ),
            )
            .child(if s.account_state != "signed-out" && s.billing_status == "loaded" && s.billing_available {
                let offer_alto = s.billing_access != "granted";
                motion::interactive_row(
                    row().key(if offer_alto { "account-upgrade-row" } else { "account-usage-row" })
                        .role("button")
                        .label(if offer_alto { "Upgrade to Alto" } else { "Usage" })
                        .w_full().px(14.0).py(9.0).gap(8.0).items_center()
                        .child(rune::icon(if offer_alto { &crate::central_icons::CI_ARROW_UP_CIRCLE } else { &crate::central_icons::CI_GAUGE }, 13.0).color(k.c.text_muted))
                        .child(text(if offer_alto { "Upgrade to Alto" } else { "Usage" }.to_string()).font(type_::body()).color(k.c.text_base)),
                    k.c.layer_02,
                )
                .on_press(|s: &mut ShellState| {
                    s.account_popover_open = false;
                    s.surface = "settings".into();
                    s.settings_section = "usage".into();
                })
                .into()
            } else {
                el().key("account-usage-none").w(0.0).h(0.0).into()
            })
            .child(el().key("account-popover-sep").w_full().h(1.0).fill(k.c.border_base))
            .child(
                motion::interactive_row(
                    row().key("account-settings-row").role("button").label("Settings").w_full().px(14.0).py(9.0).gap(8.0).items_center()
                        .child(rune::icon(&rune_theme_opencode::icons::SETTINGS_GEAR, 13.0).color(k.c.text_muted))
                        .child(text("Settings".to_string()).font(type_::body()).color(k.c.text_base))
                        .child(el().key("account-settings-spacer").grow(1.0))
                        .child(text(platform_shortcut_label("\u{2318},", "Ctrl+,").to_string()).font(type_::mono_caption()).color(k.c.text_faint)),
                    k.c.layer_02,
                )
                .on_press(|s: &mut ShellState| open_settings_surface(s)),
            ),
    );
    rune_kit::popover::anchored(k, panel, "rail-account", rune_kit::Placement::TopStart, 6.0)
}

pub(super) fn translucent_sidebar_on(s: &ShellState) -> bool {
    s.settings_toggles
        .get("translucent-sidebar")
        .copied()
        .unwrap_or(true)
}

/// Wraps a sidebar/rail surface in native macOS vibrancy (`SystemMaterial::Sidebar`)
/// with a real translucent dark/light tint child layer so the vibrancy stays rich,
/// dark, and high-contrast (on macOS, `NSVisualEffectView` replaces the host's own
/// `.fill(...)`, so the tint must sit on a child overlay).
pub(super) fn wrap_vibrant_sidebar(key: &str, w: f32, dark: bool, corners: [f32; 4], inner: El) -> El {
    let tint = if dark {
        crate::theme::c("#171716").alpha(0.92)
    } else {
        let theme = crate::theme::light();
        let base = if w == crate::SIDEBAR_WIDTH { theme.sidebar } else { theme.chrome };
        base.alpha(0.92)
    };
    el().key(key.to_string())
        .w(w)
        .h_full()
        .corners(corners)
        .system_material(rune::SystemMaterial::Sidebar)
        .child(
            el().key(format!("{key}-tint"))
                .w_full()
                .h_full()
                .corners(corners)
                .fill(tint)
                .child(inner),
        )
}

pub(super) fn sidebar_surface_menu_overlay(s: &ShellState, k: &Kit) -> El {
    if !s.sidebar_surface_menu_open {
        return el().key("sidebar-surface-menu-none");
    }
    let item = |key: &str, title: &str, desc: &str, active: bool| {
        row().key(key)
            .role("button")
            .label(title.to_string())
            .w_full()
            .px(10.0)
            .py(7.0)
            .gap(8.0)
            .radius(8.0)
            .items_center()
            .fill(if active { k.c.layer_02 } else { Color::TRANSPARENT })
            .hover_fill(k.c.layer_02)
            .child(
                col().key(format!("{key}-copy"))
                    .grow(1.0)
                    .gap(2.0)
                    .child(text(title.to_string()).font(rune::TextStyle::new(13.5, 500.0)).color(k.c.text_base))
                    .child(text(desc.to_string()).font(rune::TextStyle::new(11.5, 400.0)).color(k.c.text_muted)),
            )
            .child(if active {
                text("\u{2713}".to_string()).font(type_::body()).color(k.c.text_base)
            } else {
                el().key(format!("{key}-chk-empty")).w(10.0)
            })
    };
    let panel = motion::popover_motion(
        col().key("sidebar-surface-menu")
            .w(248.0)
            .px(5.0)
            .py(5.0)
            .gap(2.0)
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    )
        .child(
            item("ssm-synara", "Synara", "Build, debug, ship", s.surface == "chat" && s.sidebar_mode != "hubs")
                .on_press(|s: &mut ShellState| {
                    s.surface = "chat".into();
                    s.sidebar_mode = "home".into();
                    s.sidebar_surface_menu_open = false;
                }),
        )
        .children(crate::hubs::enabled(s).then(||
            item("ssm-hubs", "Hubs", "Coordinated across repos", s.surface == "hubs" || s.sidebar_mode == "hubs")
                .on_press(|s: &mut ShellState| {
                    s.sidebar_surface_menu_open = false;
                    open_rail_item(s, "hubs");
                }),
        ))
        .child(el().key("ssm-div").w_full().h(1.0).fill(k.c.border_base))
        .child(
            item("ssm-alto", "Synara Alto (Pro)", "Design, Remote & Pro plan", s.surface == "settings" && s.settings_section == "alto")
                .on_press(|s: &mut ShellState| {
                    s.surface = "settings".into();
                    s.settings_section = "alto".into();
                    s.sidebar_surface_menu_open = false;
                    crate::commands::send(crate::commands::ShellCommand::FetchBillingStatus);
                }),
        );
    rune_kit::popover::anchored(
        k,
        panel,
        "sh-surface-btn",
        rune_kit::Placement::BottomStart,
        6.0,
    )
}

pub(super) fn more_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream AppRailMoreMenu: side right of the rail "…" button, 256px panel —
    // Hubs (studio) row, "Spaces in the rail" checkboxes, "Projects in the rail"
    // checkboxes, Customize.
    if !s.more_menu_open {
        return el().key("more-menu-none");
    }
    let mut panel = motion::popover_motion(
        col().key("more-menu")
            .modal(true, |s: &mut ShellState| s.more_menu_open = false)
            .w(256.0)
            .py(6.0)
            .gap(2.0)
            .px(4.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    )
        .child(
            row().key("more-plugins")
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(text("Plugins & Skills".to_string()).font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.more_menu_open = false;
                    s.sidebar_mode = "home".into();
                    s.plugins_provider_filter = plugin_library_preferred_provider(s);
                    s.surface = "plugins".into();
                    crate::commands::send(crate::commands::ShellCommand::FetchPluginLibrary);
                }),
        )
        .children(RAIL_ITEMS.iter().filter(|item| !item.3 && (item.0 != "hubs" || crate::hubs::enabled(s))).map(|&(surface, label, icon, _)| {
            row().key(format!("more-{surface}"))
                .role("button")
                .label(label)
                .w_full()
                .px(10.0)
                .py(5.0)
                .gap(8.0)
                .items_center()
                .radius(6.0)
                .hover_fill(k.c.layer_02)
                .child(rune::icon(icon, 14.0).color(k.c.text_muted))
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| open_rail_item(s, surface))
        }).collect::<Vec<El>>())
        .child(el().key("more-sep-1").h(1.0).w_full().fill(k.c.border_base))
        .child(
            el().key("more-spaces-label").px(10.0).py(3.0).child(
                text("Spaces in the rail").font(type_::mono_caption()).color(k.c.text_faint),
            ),
        )
        .children(if s.spaces.is_empty() {
            vec![el().key("more-no-spaces").px(10.0).py(3.0).child(
                text("No spaces yet").font(type_::body()).color(k.c.text_faint),
            ).into()]
        } else {
            s.spaces.iter().map(|(sid, sname)| {
                let key = format!("space:{sid}");
                row().key(format!("more-space-{sid}"))
                    .role("button")
                    .w_full()
                    .px(10.0)
                    .py(5.0)
                    .radius(6.0)
                    .child(text(sname.clone()).font(type_::body()).color(k.c.text_base))
                    .on_press(move |s: &mut ShellState| {
                        if let Some(pos) = s.rail_pins.iter().position(|x| *x == key) {
                            s.rail_pins.remove(pos);
                        } else {
                            s.rail_pins.push(key.clone());
                        }
                        crate::preferences::save_navigation(s);
                    })
                    .into()
            }).collect::<Vec<El>>()
        })
        .child(el().key("more-sep-2").h(1.0).w_full().fill(k.c.border_base))
        .child(
            el().key("more-projects-label").px(10.0).py(3.0).child(
                text("Projects in the rail").font(type_::mono_caption()).color(k.c.text_faint),
            ),
        );
    if s.projects.is_empty() {
        panel = panel.child(
            el().key("more-no-projects").px(10.0).py(3.0).child(
                text("No projects yet").font(type_::body()).color(k.c.text_faint),
            ),
        );
    }
    for p in &s.projects {
        let key = format!("project:{}", p.id);
        let label = p.name.clone();
        panel = panel.child(
            row().key(format!("more-pin-{}", p.id))
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .items_center()
                .child(text(label).font(type_::body()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    if let Some(pos) = s.rail_pins.iter().position(|x| *x == key) {
                        s.rail_pins.remove(pos);
                    } else {
                        s.rail_pins.push(key.clone());
                    }
                    crate::preferences::save_navigation(s);
                }),
        );
    }
    panel = panel
        .child(el().key("more-sep-3").h(1.0).w_full().fill(k.c.border_base))
        .child(
            row().key("more-customize")
                .role("button")
                .w_full()
                .px(10.0)
                .py(5.0)
                .radius(6.0)
                .child(text("Customize…".to_string()).font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| {
                    s.more_menu_open = false;
                    open_settings_surface(s);
                    s.settings_section = "layout".into();
                }),
        );
    rune_kit::popover::anchored(
        k,
        panel,
        "rail-more",
        rune_kit::Placement::RightStart,
        4.0,
    )
}

pub(super) fn close_extras_menu(s: &mut ShellState) {
    s.extras_menu_open = false;
    s.extras_view = "main".to_string();
}

pub(super) fn extras_menu_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream composer "+" extras panel: files, window capture, goal, mode rows, fast toggle.
    if !s.extras_menu_open {
        return el().key("extras-menu-none");
    }
    let mut panel = motion::popover_motion(
        col().key("extras-menu")
            .w(268.0)
            .py(4.0)
            .px(4.0)
            .gap(1.0)
            .radius(10.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base),
    );
    fn menu_row(key: &str, icon: &'static rune::Icon, label: &str, k: &Kit, trailing: &str) -> El {
        motion::interactive_row(
            row().key(format!("extras-{key}"))
                .role("button")
                .label(label.to_string())
                .w_full()
                .px(8.0)
                .py(5.0)
                .radius(6.0)
                .gap(8.0)
                .items_center()
                .child(rune::icon(icon, 13.0).color(k.c.text_muted))
                .child(text(label.to_string()).font(type_::body()).color(k.c.text_base)),
            k.c.layer_02,
        )
            .child(el().key(format!("extras-spacer-{key}")).grow(1.0))
            .child(text(trailing.to_string()).font(type_::body()).color(k.c.text_muted))
    }
    if s.extras_view == "windows" {
        panel = panel.child(
            menu_row("back", &rune_theme_opencode::icons::CHEVRON_DOWN, "Back", k, "")
                .on_press(|s: &mut ShellState| {
                    s.extras_view = "main".to_string();
                }),
        );
        panel = panel.child(
            el().key("extras-win-sep").w_full().h(1.0).my(3.0).fill(k.c.border_base),
        );
        #[cfg(target_os = "macos")]
        if s.appsnap.windows.is_empty() {
            let caption = if s.appsnap.window_status.is_empty() { "Loading windows…" } else { &s.appsnap.window_status };
            panel = panel.child(el().key("extras-win-caption").px(8.).py(5.).child(
                text(caption.to_owned()).w(238.).wrap().font(type_::body()).color(k.c.text_muted)));
        } else {
            let mut windows = col().key("appsnap-window-list").w_full()
                .h((s.appsnap.windows.len() as f32 * 32.).min(256.))
                .scroll(rune::ScrollSpec::default());
            for (id, label) in &s.appsnap.windows {
                let id = *id;
                let short = if label.chars().count() > 31 {
                    format!("{}…", label.chars().take(30).collect::<String>())
                } else {
                    label.clone()
                };
                windows = windows.child(menu_row(&format!("win-{id}"), &rune_theme_opencode::icons::WORKSPACE, &short, k, "")
                    .label(label.clone()).h(32.).on_press(move |s: &mut ShellState| {
                        close_extras_menu(s);
                        crate::appsnap::windows(s, Some(id));
                    }));
            }
            panel = panel.child(windows);
        }
        #[cfg(not(target_os = "macos"))]
        {
            panel = panel.child(el().key("extras-win-caption").px(8.).py(5.).child(
                text("Window capture requires macOS.").font(type_::body()).color(k.c.text_muted)));
        }
        return rune_kit::popover::anchored(
            k,
            panel.on_background_press(|_s: &mut ShellState| {}),
            "composer-plus",
            rune_kit::Placement::TopStart,
            4.0,
        );
    }
    fn menu_hint_row(key: &str, icon: &'static rune::Icon, label: &str, hint: &str, k: &Kit) -> El {
        row().key(format!("extras-{key}"))
            .role("button")
            .label(label.to_string())
            .w_full()
            .px(8.0)
            .py(5.0)
            .radius(6.0)
            .gap(8.0)
            .items_center()
            .child(rune::icon(icon, 13.0).color(k.c.text_muted))
            .child(text(label.to_string()).font(type_::body()).color(k.c.text_base))
            .child(el().key(format!("extras-hint-sp-{key}")).grow(1.0))
            .child(text(hint.to_string()).font(type_::mono_caption()).color(k.c.text_faint))
    }
    panel = panel.child(
        text("Add".to_string()).font(type_::mono_caption()).color(k.c.text_faint),
    );
    panel = panel.child(
        menu_hint_row("paste-img", &rune_theme_opencode::icons::FILE_DOCUMENT, "Paste image", platform_shortcut_label("⌘V", "Ctrl+V"), k)
            .on_press(|s: &mut ShellState| {
                s.extras_menu_open = false;
                crate::commands::send(crate::commands::ShellCommand::PasteClipboardImage);
            }),
    );
    panel = panel.child(
        menu_hint_row("files", &rune_theme_opencode::icons::FILE_DOCUMENT, "Files and folders", "", k)
            .on_press_tx(|s: &mut ShellState, tx: &mut rune::Tx| {
                s.extras_menu_open = false;
                let options = rune::FileDialogOptions::default();
                tx.open_files(options, |s: &mut ShellState, result, _| {
                    if let Ok(Some(paths)) = result {
                        for p in paths {
                            let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string());
                            if !s.attachments.contains(&name) {
                                s.attachments.push(name);
                            }
                        }
                    }
                });
            }),
    );
    panel = panel.child(
        menu_hint_row("attach-window", &rune_theme_opencode::icons::WORKSPACE, "Attach a window", "Capture", k)
            .on_press(|s: &mut ShellState| {
                #[cfg(target_os = "macos")]
                {
                    s.extras_view = "windows".to_string();
                    crate::appsnap::windows(s, None);
                }
                #[cfg(not(target_os = "macos"))]
                crate::commands::push_error_toast(s, "AppSnap unavailable", "Window capture requires macOS.");
            }),
    );
    panel = panel.child(
        menu_hint_row("goal", &rune_theme_opencode::icons::DOT_GRID, "Goal", "Set a goal to keep pursuing", k)
            .on_press(|s: &mut ShellState| {
                if s.prompt.text.is_empty() {
                    s.prompt = rune::TextEdit::new("/goal ");
                } else if !s.prompt.text.starts_with("/goal") {
                    s.prompt = rune::TextEdit::new(format!("/goal {}", s.prompt.text));
                }
                s.extras_menu_open = false;
            }),
    );
    let plan_on = s.interaction_mode == "plan";
    let debug_on = s.interaction_mode == "debug";
    panel = panel.child(
        menu_hint_row("plan", &rune_theme_opencode::icons::FILE_DOCUMENT, "Plan mode", if plan_on { "Turn plan mode off" } else { "Turn plan mode on" }, k)
            .on_press(|s: &mut ShellState| {
                let mode = if s.interaction_mode == "plan" { "default" } else { "plan" };
                crate::commands::set_chat_mode(s, crate::commands::ChatMode::Interaction(mode));
                s.extras_menu_open = false;
            }),
    );
    panel = panel.child(
        menu_hint_row("debug", &rune_theme_opencode::icons::OUTLINE_DOTS, "Debug mode", if debug_on { "Turn debug mode off" } else { "Turn debug mode on" }, k)
            .on_press(|s: &mut ShellState| {
                let mode = if s.interaction_mode == "debug" { "default" } else { "debug" };
                crate::commands::set_chat_mode(s, crate::commands::ChatMode::Interaction(mode));
                s.extras_menu_open = false;
            }),
    );
    rune_kit::popover::anchored(
        k,
        panel.on_background_press(|_s: &mut ShellState| {}),
        "composer-plus",
        rune_kit::Placement::TopStart,
        4.0,
    )
}

pub(super) fn rename_overlay(s: &ShellState, k: &Kit) -> El {
    // upstream rename dialog: centered card with the title input and Save/Cancel.
    let snooze = s.snooze_thread.is_some();
    let action = if snooze { "Snooze" } else { "Save" };
    let input_label = if snooze { "Date and time (YYYY-MM-DD HH:MM)" } else { "Thread title" };
    let invalid = snooze && crate::thread_actions::deadline(&s.rename_input.text, chrono::Local::now()).is_none();
    let mut presets = row().key("snooze-presets").gap(4.);
    if snooze {
        for (minutes, label) in [(30, "30 min"), (60, "1 hour"), (120, "2 hours"), (0, "Tomorrow 9am")] {
            presets = presets.child(el().key(format!("snooze-{minutes}")).role("button")
                .label(label).px(6.).py(4.).radius(6.).hover_fill(k.c.layer_02)
                .child(text(label).font(type_::ui_sm()).color(k.c.text_base))
                .on_press(move |s: &mut ShellState| {
                    let now = chrono::Local::now();
                    let until = if minutes == 0 {
                        now.date_naive().succ_opt().and_then(|d| d.and_hms_opt(9,0,0))
                            .and_then(|d| d.and_local_timezone(chrono::Local).earliest())
                    } else { Some(now + chrono::Duration::minutes(minutes)) };
                    if let Some(until) = until { crate::thread_actions::set_deadline(s, until); }
                }));
        }
    }
    let card = motion::dialog_pop_motion(
        col().key("rename-card")
            .w(400.0)
            .radius(12.0)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_base)
            .px(16.0)
            .py(16.0)
            .gap(12.0),
    )
        .child(
            text(if snooze { "Snooze until" } else { "Rename thread" }).font(type_::title()).color(k.c.text_base),
        )
        .children(snooze.then_some(presets))
        .children(snooze.then(|| text(input_label).font(type_::ui_sm()).color(k.c.text_muted).into()))
        .child(
            row().key("rename-input-row")
                .w_full()
                .px(8.0)
                .py(6.0)
                .radius(7.0)
                .border(1.0, k.c.border_base)
                .child(
                    rune::text_input(&s.rename_input, type_::body())
                        .key("rename-input")
                        .grow(1.0)
                        .color(k.c.text_base)
                        .caret(k.c.text_base, k.c.text_accent.alpha(0.3))
                        .label(input_label).placeholder(input_label, k.c.text_muted)
                        .autofocus()
                        .on_edit(|s: &mut ShellState| &mut s.rename_input)
                        .on_submit(|s: &mut ShellState, _| crate::thread_actions::submit_dialog(s)),
                ),
        )
        .child(
            row().key("rename-buttons")
                .w_full()
                .gap(8.0)
                .child(el().key("rename-spacer").grow(1.0))
                .child(
                    el().key("rename-cancel")
                        .role("button")
                        .label("Cancel")
                        .px(12.0)
                        .py(6.0)
                        .radius(7.0)
                        .border(1.0, k.c.border_base)
                        .child(text("Cancel".to_string()).font(type_::body()).color(k.c.text_base))
                        .on_press(|s: &mut ShellState| {
                            s.snooze_thread = None;
                            s.rename_thread = None;
                        }),
                )
                .child(
                    el().key("rename-save")
                        .role("button").label(action).disabled(invalid)
                        .px(12.0).py(6.0).radius(7.0).fill(k.c.text_accent)
                        .child(text(action).font(type_::body()).color(crate::theme::c("#ffffff")))
                        .on_press(crate::thread_actions::submit_dialog),
                ),
        );
    el().key("rename-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            el().key("rename-backdrop")
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(crate::theme::c("#000000").alpha(0.4))
                .on_press(|s: &mut ShellState| {
                    s.snooze_thread = None;
                    s.rename_thread = None;
                }),
        )
        .child(card)
        .into()
}

pub(super) fn thread_menu_overlay(s: &ShellState, k: &Kit, width: f32, height: f32) -> El {
    // Anchor at the secondary press or the accessible action button.
    let Some((tid, x, y)) = s.thread_menu.clone() else {
        return el().key("thread-menu-none");
    };
    let thread = s.threads.iter().find(|t| t.id == tid);
    let pinned = thread.is_some_and(|t| t.pinned);
    let mut panel = col().key("thread-menu")
        .w(232.0)
        .py(4.0)
        .px(4.0)
        .gap(1.0)
        .radius(10.0)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_base)
        .max_h((height - 16.).max(32.)).scroll(rune::ScrollSpec::default())
        .pin(Some(x.min(width - 240.).max(8.)), Some(y.min(height - 430.).max(8.)), None, None);
    // upstream row: leading 12px icon + label; destructive rows red.
    fn tmenu_row2(key: &str, icon: &'static rune::Icon, label: &str, destructive: bool, k: &Kit) -> El {
        row().key(format!("tm-{key}"))
            .role("button")
            .label(label.to_string())
            .w_full()
            .px(8.0)
            .py(5.0)
            .gap(8.0)
            .radius(6.0)
            .items_center()
            .child(rune::icon(icon, 12.0).color(if destructive { crate::theme::c("#e5484d") } else { k.c.text_muted }))
            .child(text(label.to_string()).font(type_::body()).color(if destructive { crate::theme::c("#e5484d") } else { k.c.text_base }))
    }
    fn tmenu_sep(key: &str, k: &Kit) -> El {
        el().key(format!("tm-sep-{key}")).h(1.0).w_full().my(3.0).fill(k.c.border_base).into()
    }
    let tid_ren = tid.clone();
    let ren_title = s.threads.iter().find(|t| t.id == tid).map(|t| t.title.clone()).unwrap_or_default();
    panel = panel.child(
        tmenu_row2("rename", &crate::central_icons::CI_PENCIL, "Rename", false, k)
            .on_press(move |s: &mut ShellState| {
                s.rename_input = TextEdit::new(&ren_title);
                s.rename_thread = Some(tid_ren.clone());
                s.thread_menu = None;
            }),
    );
    let tid_pin = tid.clone();
    panel = panel.child(
        tmenu_row2("pin", &crate::central_icons::CI_PIN, if pinned { "Unpin" } else { "Pin" }, false, k)
            .on_press(move |s: &mut ShellState| {
                if let Some(t) = s.threads.iter_mut().find(|t| t.id == tid_pin) {
                    t.pinned = !t.pinned;
                    crate::commands::send(crate::commands::ShellCommand::PinThread(tid_pin.clone(), t.pinned));
                }
                s.thread_menu = None;
            }),
    );
    let tid_unread = tid.clone();
    panel = panel.child(
        tmenu_row2("mark-unread", &rune_theme_opencode::icons::EYE, "Mark unread", false, k)
            .on_press(move |s: &mut ShellState| {
                crate::thread_actions::mark_unread(s, &tid_unread);
                s.thread_menu = None;
            }),
    );
    if let Some(t) = s.threads.iter().find(|t| t.id == tid && crate::thread_actions::can_snooze(s, t)) {
        let id = tid.clone();
        panel = panel.child(tmenu_row2("snooze", &crate::central_icons::CI_CLOCK, "Snooze", false, k)
            .on_press_tx(move |s: &mut ShellState, tx| crate::thread_actions::open_snooze(s, id.clone(), tx)));
        if t.snoozed_until.is_some() {
            let id = tid.clone();
            panel = panel.child(tmenu_row2("return", &crate::central_icons::CI_CLOCK, "Return now", false, k)
                .on_press(move |s: &mut ShellState| {
                    crate::commands::send(crate::commands::ShellCommand::SnoozeThread(id.clone(), None));
                    s.thread_menu = None;
                }));
        }
    }
    panel = panel.child(tmenu_sep("copy", k));
    let tid_copy = tid.clone();
    if let Some(path) = crate::commands::thread_workspace_cwd(s, &tid) {
        panel = panel.child(tmenu_row2("copy", &rune_theme_opencode::icons::COPY, "Copy", false, k)
            .on_press_tx(move |_: &mut ShellState, tx| {
                let path = path.clone();
                let id = tid_copy.clone();
                let menu = rune::PopupMenu::new().items([
                    rune::PopupItem::new("path", "Path"),
                    rune::PopupItem::new("thread", "Thread ID"),
                ]);
                tx.popup_menu(menu, "tm-copy", move |s: &mut ShellState, choice, tx| {
                    match choice.as_deref() {
                        Some("path") => tx.copy(path.clone()),
                        Some("thread") => tx.copy(id.clone()),
                        _ => return,
                    }
                    s.thread_menu = None;
                });
            }));
        let target = tid.clone();
        panel = panel.child(tmenu_row2("terminal", &rune_theme_opencode::icons::TERMINAL, "Open Path in Terminal", false, k)
            .on_press_tx(move |s: &mut ShellState, tx| {
                s.thread_menu = None;
                crate::commands::open_thread_path(s, target.clone(), tx);
            }));
    } else {
        panel = panel.child(tmenu_row2("copy-id", &rune_theme_opencode::icons::COPY, "Copy Thread ID", false, k)
            .on_press_tx(move |s: &mut ShellState, tx| {
                tx.copy(tid_copy.clone());
                s.thread_menu = None;
            }));
    }
    #[cfg(target_os = "macos")]
    {
        let target = tid.clone();
        panel = panel.child(
            tmenu_row2("pop-out", &crate::central_icons::CI_EXTERNAL, "Pop Out in New Window", false, k)
                .on_press_tx(move |s: &mut ShellState, tx| {
                    s.thread_menu = None;
                    crate::quick_chat::pop_out(s, target.clone(), tx);
                }),
        );
    }
    panel = panel.child(tmenu_sep("act", k));
    if thread.is_some_and(|t| t.parent_thread_id.is_empty()) {
        let tid_arch = tid.clone();
        panel = panel.child(tmenu_row2("archive", &crate::central_icons::CI_ARCHIVE, "Archive", false, k)
            .on_press(move |s: &mut ShellState| {
                crate::project_menu::request_archive(s, tid_arch.clone());
                s.thread_menu = None;
            }));
    }
    let tid_del = tid.clone();
    let confirming = s.thread_menu_delete_confirm.as_deref() == Some(tid.as_str());
    panel = panel.child(
        tmenu_row2("delete", &crate::central_icons::CI_TRASH_CAN_SIMPLE, if confirming { "Confirm delete" } else { "Delete" }, true, k)
            .on_press(move |s: &mut ShellState| {
                if s.settings_toggles.get("chats-confirm-delete") == Some(&false)
                    || s.thread_menu_delete_confirm.as_deref() == Some(tid_del.as_str()) {
                    crate::commands::send(crate::commands::ShellCommand::DeleteThread(tid_del.clone()));
                    s.thread_menu_delete_confirm = None;
                    s.thread_menu = None;
                } else {
                    s.thread_menu_delete_confirm = Some(tid_del.clone());
                }
            }),
    );
    if let Some(index) = s.thread_tabs.iter().position(|id| id == &tid) {
        use crate::thread_tabs::Close;
        for (key, title, scope, show) in [
            ("close-tab", "Close tab", Close::Single, true),
            ("close-left", "Close tabs to the left", Close::Left, index > 0),
            ("close-right", "Close tabs to the right", Close::Right, index + 1 < s.thread_tabs.len()),
            ("close-others", "Close other tabs", Close::Others, s.thread_tabs.len() > 1),
        ] {
            if show {
                let id = tid.clone();
                panel = panel.child(tmenu_row2(key, &rune_theme_opencode::icons::CLOSE, title, false, k)
                    .on_press_tx(move |s: &mut ShellState, tx| {
                        crate::thread_tabs::close(s, &id, scope, tx);
                        s.thread_menu = None;
                    }));
            }
        }
    }
    el().key("thread-menu-layer")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .on_press(|s: &mut ShellState| {
            s.thread_menu = None;
        })
        .child(panel)
        .into()
}
