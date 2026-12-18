use crate::commands::{self, ShellCommand};
use crate::{El, Kit, ShellState, TextEdit, col, el, row, text, type_};
use serde_json::{Value, json};

mod directory;
mod work;
pub(crate) use work::{watch, cards};
pub(crate) use directory::{disconnect, enabled, execute, poll, refresh, route, Directory, Request};

#[derive(Default)]
pub(super) struct HubForm {
    pub open: bool,
    pub saving: bool,
    pub goal: TextEdit,
    pub instructions: TextEdit,
    pub model: Option<crate::picker::PickerModelRow>,
    pub attempt: Option<HubRequest>,
}

#[derive(Clone)]
pub(crate) struct HubRequest {
    pub project: Value,
    pub config: Value,
    pub created: bool,
}

fn show_form(s: &mut ShellState) {
    crate::project_menu::close_space_creator(s);
    s.hub_form.open = true;
}

fn selection(s: &ShellState) -> Option<Value> {
    coordinator_model(s, s.hub_form.model.as_ref())
}

pub(super) fn coordinator_model(s: &ShellState, selected: Option<&crate::picker::PickerModelRow>) -> Option<Value> {
    if let Some(row) = selected {
        if !crate::picker::account_tabs(s)
            .iter()
            .any(|tab| tab.instance_id == row.instance_id)
            || !crate::picker::model_available_for_instance(
                s,
                &row.provider,
                &row.slug,
                &row.instance_id,
            )
            || !s
                .models
                .iter()
                .any(|model| model.provider == row.provider && model.slug == row.slug)
        {
            return None;
        }
        return Some(json!({
            "provider": row.provider, "model": row.slug, "instanceId": row.instance_id,
        }));
    }
    let index =
        commands::choose_enabled_model_index(&s.models, &s.disabled_providers, &s.model_slug)?;
    let model = &s.models[index];
    Some(json!({
        "provider": model.provider,
        "model": model.slug,
        "instanceId": crate::model_selection_instance_id_for_model(s, &model.provider, &model.slug),
    }))
}

pub(super) fn submit(s: &mut ShellState) {
    if s.hub_form.saving {
        return;
    }
    let title = s.space_creator_input.text.trim();
    let goal = s.hub_form.goal.text.trim();
    let instructions = s.hub_form.instructions.text.trim();
    if title.is_empty() || title.encode_utf16().count() > 160 {
        s.space_creator_error = "Enter a hub name of up to 160 characters.".into();
        return;
    }
    if goal.encode_utf16().count() > 8000 || instructions.encode_utf16().count() > 16000 {
        s.space_creator_error =
            "Use up to 8,000 characters for the goal and 16,000 for instructions.".into();
        return;
    }
    let Some(model) = selection(s) else {
        s.space_creator_error = "Choose an available coordinator model first.".into();
        return;
    };
    if s.groups_workspace_root.is_empty() {
        s.space_creator_error = "The Hubs workspace is not ready yet. Try again.".into();
        return;
    }
    // Persist both operation ids across retries, including a lost reply after project.create.
    let previous = s
        .hub_form
        .attempt
        .as_ref()
        .filter(|a| a.project["title"] == title);
    let project = previous.map(|a| a.project.clone()).unwrap_or_else(|| {
        let project_id = uuid::Uuid::new_v4().to_string();
        let root = std::path::Path::new(&s.groups_workspace_root).join(&project_id);
        json!({
            "type": "project.create", "kind": "group",
            "projectId": project_id, "title": title, "workspaceRoot": root,
            "createWorkspaceRootIfMissing": true,
            "commandId": uuid::Uuid::new_v4().to_string(), "createdAt": commands::now_iso(),
        })
    });
    let mut config = json!({
        "projectId": project["projectId"], "coordinatorName": title,
        "coordinatorModelSelection": model, "expectedRevision": 0,
        "workerRouting": {"modelSelection": model, "environment": "local"},
        "limits": {"maxConcurrentWorkers": 3, "maxNewWorkersPerTurn": 8,
            "maxWorkerCreationsPerGoal": 40, "maxAutomaticContinuationsPerGoal": 20,
            "maxRepairRoundsPerTask": 2},
        "autoMemoryEnabled": true, "goal": goal,
    });
    if !instructions.is_empty() {
        config["importedInstructions"] = json!(instructions);
    }
    config["requestId"] = previous
        .map(|a| a.config["requestId"].clone())
        .unwrap_or_default();
    if previous.is_none_or(|a| a.config != config) {
        config["requestId"] = json!(uuid::Uuid::new_v4().to_string());
    }
    let request = HubRequest {
        project,
        config,
        created: previous.is_some_and(|a| a.created),
    };
    s.hub_form.saving = true;
    s.space_creator_error.clear();
    commands::send(ShellCommand::CreateHub(request));
}

pub(super) fn field(label: &'static str,
                 height: f32,
                 edit: fn(&mut ShellState) -> &mut TextEdit,
                 input: &TextEdit, saving: bool, k:&Kit) -> El {
        col()
            .key(format!("hub-{label}"))
            .w_full()
            .gap(4.0)
            .child(text(label).font(type_::ui_sm()).color(k.c.text_base))
            .child(
                el().key(format!("hub-field-{label}"))
                    .px(8.0)
                    .py(6.0)
                    .radius(7.0)
                    .border(1.0, k.c.border_base)
                    .child(
                        rune::text_input(input, type_::body())
                            .key(format!("hub-input-{label}"))
                            .label(label)
                            .disabled(saving)
                            .w_full()
                            .h(height)
                            .color(k.c.text_base)
                            .on_edit(edit),
                    ),
            )
    .into()
}

pub(super) fn fields(s: &ShellState, k: &Kit) -> El {
    let model = selection(s);
    let name = model
        .as_ref()
        .and_then(|m| m["model"].as_str())
        .unwrap_or("No model available");
    col()
        .key("hub-fields")
        .gap(12.0)
        .child(field(
            "Goal (optional)",
            42.0,
            |s| &mut s.hub_form.goal,
            &s.hub_form.goal, s.hub_form.saving, k,
        ))
        .child(field(
            "Instructions (optional)",
            64.0,
            |s| &mut s.hub_form.instructions,
            &s.hub_form.instructions, s.hub_form.saving, k,
        ))
        .child(
            row()
                .key("hub-model")
                .role("button")
                .label("Coordinator model")
                .disabled(s.hub_form.saving)
                .w_full()
                .h(32.0)
                .px(8.0)
                .radius(7.0)
                .items_center()
                .border(1.0, k.c.border_base)
                .hover_fill(k.c.layer_02)
                .child(
                    el().key("hub-model-name").grow(1.0).min_w(0.0).child(
                        text(format!("Coordinator model · {name}"))
                            .font(type_::ui_sm())
                            .color(k.c.text_base)
                            .truncate(),
                    ),
                )
                .child(
                    rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 12.0)
                        .color(k.c.text_muted),
                )
                .on_press_tx(|s: &mut ShellState, tx| {
                    crate::picker::prepare_open(s);
                    if let Some(model) = &s.hub_form.model {
                        s.picker_tab = model.instance_id.clone();
                    }
                    s.picker_open = true;
                    crate::picker::reveal_active_tab(s, tx);
                }),
        )
        .into()
}

pub(super) fn sidebar(s: &ShellState, k: &Kit) -> El {
    let sidebar = col()
        .key("hubs-sidebar")
        .w(crate::SIDEBAR_WIDTH)
        .h_full()
        .fill(crate::theme::of(s.ui_dark_theme()).sidebar)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .px(16.0)
        .pt(6.0)
        .gap(8.0)
        .child(
            row()
                .key("hubs-header")
                .h(32.0)
                .items_center()
                .child(
                    row()
                        .key("sh-surface-btn")
                        .role("button")
                        .label("Switch sidebar surface")
                        .items_center()
                        .gap(6.0)
                        .child(
                            text("Hubs")
                                .font(crate::display_font(17.0).lh(25.5))
                                .color(k.c.text_base),
                        )
                        .child(
                            rune::icon(&rune_theme_opencode::icons::CHEVRON_DOWN, 10.0)
                                .color(k.c.text_muted),
                        )
                        .on_press(|s: &mut ShellState| s.sidebar_surface_menu_open = true),
                )
                .child(el().key("hubs-spacer").grow(1.0))
                .child(
                    el().key("hubs-search")
                        .role("button")
                        .label("Search threads")
                        .size(20.0, 20.0)
                        .center()
                        .child(
                            rune::icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS, 14.0)
                                .color(k.c.text_muted),
                        )
                        .on_press(crate::palette::open_sidebar_palette),
                ),
        )
        .child(
            row()
                .key("hubs-new")
                .role("button")
                .label("New hub")
                .h(28.0)
                .items_center()
                .gap(8.0)
                .child(
                    rune::icon(&crate::central_icons::CI_COMPOSE_PENCIL, 14.0).color(k.c.text_base),
                )
                .child(text("New hub").font(type_::body()).color(k.c.text_base))
                .on_press(show_form),
        )
        .child(
            el().key("hubs-heading")
                .pt(10.0)
                .child(text("Hubs").font(type_::body()).color(k.c.text_muted)),
        );
    let mut projects = directory::projects(s).peekable();
    let empty = projects.peek().is_none();
    let mut list = col()
        .key("hub-list")
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default());
    if let Some(error) = s.hubs.error() {
        list = list.child(text(error).w_full().wrap().font(type_::ui_sm()).color(k.c.text_muted))
            .child(el().key("retry-hubs").role("button").label("Retry").h(28.).center()
                .child(text("Retry").font(type_::body()).color(k.c.text_base))
                .on_press(|s: &mut ShellState| refresh(s, s.surface == "hubs")));
    } else if empty && !s.hubs.loading() {
        list = list.child(
            el().key("hubs-empty").pt(12.0).w_full().center().child(
                text("No hubs yet")
                    .font(type_::ui_sm())
                    .color(k.c.text_faint),
            ),
        );
    }
    let threads = crate::workspace_sidebar::order::threads(s);
    let mut groups: Vec<_> = projects.collect();
    groups.sort_by_key(|p| s.hubs.summary(&p.id)["archivedAt"].is_string());
    let mut showing_archive = false;
    for project in groups {
        let summary = s.hubs.summary(&project.id);
        let archived = summary["archivedAt"].is_string();
        if archived && !showing_archive {
            showing_archive = true;
            list = list.child(text("Archived").font(type_::ui_sm()).color(k.c.text_muted));
        }
        let mut header = row().key(format!("hub-{}", project.id)).h(32.).w_full().items_center()
            .child(el().grow(1.).min_w(0.).child(text(&project.name)
                .font(type_::label_medium()).color(k.c.text_base).truncate()));
        if summary["pausedAt"].is_string() && !archived {
            header = header.child(text("Paused").font(type_::ui_sm()).color(k.c.text_muted));
        }
        if summary["configured"] == true {
            let project_id = project.id.clone();
            header = header.child(el().key(format!("hub-actions-{project_id}"))
                .role("button").label(format!("Hub actions for {}", project.name))
                .size(24.,24.).center().radius(5.).hover_fill(k.c.layer_02)
                .disabled(s.hubs.loading())
                .child(rune::icon(&rune_theme_opencode::icons::OUTLINE_DOTS, 14.).color(k.c.text_muted))
                .on_press_tx(move |s: &mut ShellState, tx| directory::menu(s, &project_id, tx)));
        }
        list = list.child(header);
        if archived { continue; }
        let mut members: Vec<_> = threads.iter().filter(|t| s.hubs.includes(project, t)).collect();
        members.sort_by_key(|t| summary["coordinatorThreadId"] != t.id);
        for thread in members {
            let id = thread.id.clone();
            let selected = s.selected_thread.as_ref() == Some(&id);
            let name = if summary["coordinatorThreadId"] == id {
                summary["coordinatorName"].as_str().unwrap_or(&thread.title)
            } else { &thread.title };
            list = list.child(
                el().key(format!("hub-thread-{}-{id}",project.id))
                    .role("button")
                    .label(name.to_owned())
                    .fill(if selected { k.c.layer_02 } else { crate::Color::TRANSPARENT })
                    .h(28.0)
                    .px(8.0)
                    .items_center()
                    .radius(6.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        text(name)
                            .font(type_::body())
                            .color(k.c.text_muted)
                            .truncate(),
                    )
                    .on_press_tx(move |s: &mut ShellState, tx| {
                        commands::open_thread(s, id.clone(), tx);
                    }),
            );
        }
    }
    sidebar.child(list).into()
}

pub(super) fn surface(s: &ShellState, k: &Kit) -> El {
    let (title, body) = if s.hubs.loading() {
        ("Loading hubs…", "")
    } else if directory::projects(s).next().is_none() {
        (
            "No hubs yet",
            "Create one from the sidebar to coordinate work across repos.",
        )
    } else {
        ("Select a hub", "Choose a conversation from the sidebar.")
    };
    row()
        .key("hubs")
        .grow(1.0)
        .w_full()
        .children((!s.sidebar_hidden).then(|| sidebar(s, k)))
        .child(
            col()
                .key("hub-main")
                .grow(1.0)
                .min_w(0.0)
                .center()
                .gap(6.0)
                .pb(66.0)
                .child(text(title).font(type_::ui_lg()).color(k.c.text_base))
                .child(text(body).font(type_::body()).color(k.c.text_muted)),
        )
        .into()
}
