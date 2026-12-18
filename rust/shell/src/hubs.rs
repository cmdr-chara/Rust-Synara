use crate::commands::{self, ShellCommand};
use crate::{El, Kit, ShellState, TextEdit, col, el, row, text, type_};
use serde_json::{Value, json};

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
    if title.is_empty() || title.chars().count() > 160 {
        s.space_creator_error = "Enter a hub name of up to 160 characters.".into();
        return;
    }
    if goal.chars().count() > 8000 || instructions.chars().count() > 16000 {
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

pub(super) fn surface(s: &ShellState, k: &Kit) -> El {
    let mut sidebar = col()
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
    let mut projects = s
        .projects
        .iter()
        .filter(|p| matches!(p.kind.as_str(), "group" | "studio"))
        .peekable();
    let empty = projects.peek().is_none();
    let mut list = col()
        .key("hub-list")
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default());
    if empty {
        list = list.child(
            el().key("hubs-empty").pt(12.0).w_full().center().child(
                text("No hubs yet")
                    .font(type_::ui_sm())
                    .color(k.c.text_faint),
            ),
        );
    }
    for project in projects {
        list = list.child(
            text(&project.name)
                .font(type_::label_medium())
                .color(k.c.text_base)
                .truncate(),
        );
        for thread in s.threads.iter().filter(|t| {
            t.project_id == project.id && crate::workspace_sidebar::thread_sidebar_visible(t)
        }) {
            let id = thread.id.clone();
            list = list.child(
                el().key(format!("hub-thread-{id}"))
                    .role("button")
                    .label(thread.title.clone())
                    .h(28.0)
                    .px(8.0)
                    .items_center()
                    .radius(6.0)
                    .hover_fill(k.c.layer_02)
                    .child(
                        text(&thread.title)
                            .font(type_::body())
                            .color(k.c.text_muted)
                            .truncate(),
                    )
                    .on_press(move |_: &mut ShellState| {
                        commands::send(ShellCommand::OpenThread(id.clone()))
                    }),
            );
        }
    }
    sidebar = sidebar.child(list);
    let (title, body) = if empty {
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
        .children((!s.sidebar_hidden).then_some(sidebar))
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
