//! Provider/instance-scoped composer model options.
//! The persisted JSON shape follows upstream provider model options; Rune owns
//! the thread-draft storage and mutation flow.

use serde_json::Value;

use crate::state::ShellState;

pub(crate) fn primary_effort_key(
    provider: &str,
    runtime_descriptor: Option<&Value>,
) -> String {
    crate::model_traits::runtime_primary_select_key(runtime_descriptor).unwrap_or_else(|| {
        match provider {
            "claudeAgent" => "effort",
            "pi" | "omp" => "thinkingLevel",
            "opencode" => "variant",
            _ => "reasoningEffort",
        }
        .to_string()
    })
}

fn object_value(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| value.is_object())
}

pub(crate) fn sticky_options_for_instance<'a>(
    s: &'a ShellState,
    instance_id: &str,
) -> Option<&'a Value> {
    object_value(
        s.sticky_model_selections
            .get(instance_id)
            .and_then(|selection| selection.options.as_ref()),
    )
}

/// Effective provider options for one instance. A thread-local draft wins,
/// then the server-persisted thread selection; on the not-yet-created landing
/// draft the ephemeral draft wins over the sticky new-chat pick.
pub(crate) fn effective_options_for_instance<'a>(
    s: &'a ShellState,
    instance_id: &str,
) -> Option<&'a Value> {
    if let Some(thread_id) = s.selected_thread.as_deref() {
        if let Some(value) = s
            .thread_model_options
            .get(thread_id)
            .and_then(|by_instance| by_instance.get(instance_id))
            .filter(|value| value.is_object())
        {
            return Some(value);
        }
        if let Some(thread) = s.threads.iter().find(|thread| thread.id == thread_id) {
            if let Some(value) = object_value(thread.model_selection.get("options")) {
                return Some(value);
            }
        }
    }
    if s.selected_thread.is_none() {
        if let Some(value) = s
            .landing_model_options
            .get(instance_id)
            .filter(|value| value.is_object())
        {
            return Some(value);
        }
    }
    sticky_options_for_instance(s, instance_id)
}

pub(crate) fn current_model_options(s: &ShellState) -> Option<&Value> {
    let (_, instance_id, _, _) = crate::selected_model_runtime_context(s)?;
    effective_options_for_instance(s, &instance_id)
}

pub(crate) fn option_string<'a>(options: Option<&'a Value>, key: &str) -> Option<&'a str> {
    options?
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(crate) fn option_bool(options: Option<&Value>, key: &str) -> Option<bool> {
    options?.get(key).and_then(Value::as_bool)
}

pub(crate) fn current_effort(s: &ShellState) -> Option<String> {
    let (provider, _, _, descriptor) = crate::selected_model_runtime_context(s)?;
    let key = primary_effort_key(&provider, descriptor);
    option_string(current_model_options(s), &key).map(str::to_string)
}

pub(crate) fn current_fast_mode(s: &ShellState) -> Option<bool> {
    option_bool(current_model_options(s), "fastMode")
}

pub(crate) fn merge_option_patch(
    provider: &str,
    existing: Option<&Value>,
    patch: Vec<(String, Option<Value>)>,
) -> Option<Value> {
    let patch_has_fast_mode = patch.iter().any(|(key, _)| key == "fastMode");
    let mut object = existing
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (key, value) in patch {
        match value {
            Some(value) => {
                object.insert(key, value);
            }
            None => {
                object.remove(&key);
            }
        }
    }
    if provider == "codex" {
        if patch_has_fast_mode {
            object.remove("serviceTier");
        } else if object.get("serviceTier").and_then(Value::as_str) == Some("ultrafast") {
            object.remove("fastMode");
        }
    }
    (!object.is_empty()).then_some(Value::Object(object))
}

pub(crate) fn current_thinking_enabled(s: &ShellState) -> Option<bool> {
    let (provider, _, slug, descriptor) = crate::selected_model_runtime_context(s)?;
    if !crate::model_traits::supports_thinking_control(&provider, &slug, descriptor) {
        return None;
    }
    let stored = option_bool(current_model_options(s), "thinking");
    let runtime = crate::model_traits::descriptor_boolean_current(descriptor, "thinking");
    let cursor = (provider == "cursor")
        .then(|| crate::model_traits::cursor_boolean_model_parameter(&slug, "thinking"))
        .flatten();
    Some(stored.or(runtime).or(cursor).unwrap_or(true))
}

/// Display state of the fast lane. Transport still uses the explicit draft
/// value; provider-reported current state only affects what the control shows.
pub(crate) fn effective_fast_mode_enabled(s: &ShellState) -> bool {
    let Some((provider, _, slug, descriptor)) = crate::selected_model_runtime_context(s) else {
        return false;
    };
    let stored = option_bool(current_model_options(s), "fastMode");
    let runtime = crate::model_traits::descriptor_boolean_current(descriptor, "fastMode");
    let cursor = (provider == "cursor")
        .then(|| crate::model_traits::cursor_boolean_model_parameter(&slug, "fast"))
        .flatten();
    stored.or(runtime).or(cursor).unwrap_or(false)
}

pub(crate) fn current_ultrafast_supported(s: &ShellState) -> bool {
    crate::selected_model_runtime_context(s)
        .map(|(provider, _, _, descriptor)| {
            crate::model_traits::supports_ultrafast_mode(&provider, descriptor)
        })
        .unwrap_or(false)
}

pub(crate) fn current_ultrafast_enabled(s: &ShellState) -> bool {
    option_string(current_model_options(s), "serviceTier") == Some("ultrafast")
}

pub(crate) fn current_context_window_selection(
    s: &ShellState,
) -> Option<(crate::model_traits::ModelSelectTrait, String)> {
    let (provider, _, slug, descriptor) = crate::selected_model_runtime_context(s)?;
    let trait_ = crate::model_traits::context_window_trait_for_model(&provider, &slug, descriptor)?;
    let options = current_model_options(s);
    let selected = if provider == "claudeAgent" {
        option_string(options, "autoCompactWindow").or_else(|| option_string(options, "contextWindow"))
    } else {
        option_string(options, &trait_.id)
    };
    let value = crate::model_traits::select_trait_value(&trait_, selected)?;
    Some((trait_, value))
}

/// Claude context size is thread-specific upstream and deliberately is not
/// carried into the sticky cross-thread selection.
pub(crate) fn strip_nonsticky_options(provider: &str, options: Option<&Value>) -> Option<Value> {
    if provider != "claudeAgent" {
        return options.cloned();
    }
    let mut object = options?.as_object()?.clone();
    object.remove("contextWindow");
    object.remove("autoCompactWindow");
    (!object.is_empty()).then_some(Value::Object(object))
}
