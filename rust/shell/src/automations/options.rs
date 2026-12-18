use super::*;
use crate::model_traits as traits;

fn patch(s: &mut ShellState, id: String, value: Value) {
    let model = &mut s.automation_form.model;
    let provider = model["provider"].as_str().unwrap_or_default();
    let next = crate::model_options::merge_option_patch(
        provider,
        model.get("options"),
        vec![(id, Some(value))],
    );
    model["options"] = json!(next);
}

fn select(s: &ShellState, spec: traits::ModelSelectTrait, k: &Kit) -> El {
    let model = &s.automation_form.model;
    let current = traits::select_trait_value(&spec, model["options"][&spec.id].as_str());
    let selected = spec
        .options
        .iter()
        .find(|item| Some(&item.value) == current.as_ref());
    let value = selected.map_or("Choose", |choice| choice.label.as_str());
    let key = format!("option-{}", spec.id);
    let caption = format!("{} · {value}", spec.label);
    button(&key, &spec.label, &caption, k)
        .border(1., k.c.border_base)
        .disabled(s.automation_form.saving || s.automation_form.picking)
        .on_press_tx(move |s: &mut ShellState, tx| {
            let items = spec
                .options
                .iter()
                .map(|choice| PopupItem::new(choice.value.clone(), choice.label.clone()));
            let id = spec.id.clone();
            s.automation_form.picking = true;
            tx.popup_menu(
                PopupMenu::new().items(items),
                format!("automation-{key}"),
                move |s: &mut ShellState, choice, _| {
                    s.automation_form.picking = false;
                    if let Some(value) = choice {
                        patch(s, id.clone(), json!(value));
                    }
                },
            );
        })
}

pub(super) fn controls(s: &ShellState, k: &Kit) -> Option<El> {
    let model = &s.automation_form.model;
    let provider = model["provider"].as_str()?;
    let slug = model["model"].as_str()?;
    let descriptor = traits::runtime_descriptor_for_model(
        &s.model_runtime_descriptors,
        instance(model),
        provider,
        slug,
    );
    let effort = crate::model_options::primary_effort_key(provider, descriptor);
    let mut selects = Vec::new();
    let mut toggles = Vec::new();
    if let Some(rows) = descriptor.and_then(|d| d["optionDescriptors"].as_array()) {
        for row in rows {
            let Some(id) = row["id"].as_str().filter(|v| !v.is_empty()) else {
                continue;
            };
            match row["type"].as_str() {
                Some("boolean") => toggles.push((id, row["label"].as_str().unwrap_or(id))),
                Some("select") if id != effort => selects.extend(traits::parse_select_trait(row)),
                _ => {}
            }
        }
    } else {
        selects.extend(traits::context_window_trait_for_model(
            provider, slug, descriptor,
        ));
        if traits::supports_thinking_control(provider, slug, descriptor) {
            toggles.push(("thinking", "Thinking"));
        }
    }
    if traits::supports_fast_control(provider, slug, descriptor)
        && !toggles.iter().any(|(id, _)| *id == "fastMode")
    {
        toggles.push(("fastMode", "Fast mode"));
    }
    let mut controls: Vec<El> = selects
        .into_iter()
        .filter(|spec| !spec.options.is_empty() && spec.id != effort)
        .map(|spec| select(s, spec, k))
        .collect();
    for (id, label) in toggles {
        let enabled = model["options"][id]
            .as_bool()
            .or_else(|| traits::descriptor_boolean_current(descriptor, id))
            .or_else(|| {
                (provider == "cursor")
                    .then(|| {
                        traits::cursor_boolean_model_parameter(
                            slug,
                            if id == "fastMode" { "fast" } else { id },
                        )
                    })
                    .flatten()
            })
            .unwrap_or(id == "thinking");
        let caption = format!("{label} · {}", if enabled { "On" } else { "Off" });
        let id = id.to_owned();
        controls.push(
            button(&format!("option-{id}"), label, &caption, k)
                .border(1., k.c.border_base)
                .disabled(s.automation_form.saving || s.automation_form.picking)
                .on_press(move |s: &mut ShellState| patch(s, id.clone(), json!(!enabled))),
        );
    }
    if traits::supports_ultrafast_mode(provider, descriptor) {
        let enabled = model["options"]["serviceTier"] == "ultrafast";
        let caption = if enabled { "Ultrafast · On" } else { "Ultrafast · Off" };
        controls.push(
            button("option-ultrafast", "Ultrafast", caption, k)
                .border(1., k.c.border_base)
                .disabled(s.automation_form.saving || s.automation_form.picking)
                .on_press(move |s: &mut ShellState| {
                    if enabled {
                        patch(s, "fastMode".into(), json!(false));
                    } else {
                        patch(s, "serviceTier".into(), json!("ultrafast"));
                    }
                }),
        );
    }
    if controls.is_empty() {
        return None;
    }
    Some(
        col()
            .key("automation-model-options")
            .gap(6.)
            .children({
                let mut iter = controls.into_iter().peekable();
                let mut rows = Vec::new();
                while iter.peek().is_some() {
                    rows.push(
                        row()
                            .key(format!("automation-options-{}", rows.len()))
                            .items_center()
                            .gap(8.)
                            .children(iter.by_ref().take(3)),
                    );
                }
                rows
            })
            .into(),
    )
}
