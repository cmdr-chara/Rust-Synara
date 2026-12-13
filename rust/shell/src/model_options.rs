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
/// then the server-persisted thread selection, then the sticky new-chat pick.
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

pub(crate) fn current_fast_mode_enabled(s: &ShellState) -> bool {
    current_fast_mode(s) == Some(true)
}

pub(crate) fn merge_option_patch(
    existing: Option<&Value>,
    patch: Vec<(String, Option<Value>)>,
) -> Option<Value> {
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
    (!object.is_empty()).then_some(Value::Object(object))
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
