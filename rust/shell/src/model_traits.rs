//! Runtime-aware model trait helpers mirrored from the upstream composer.
//! Static fallback behavior stays deliberately small until the full static
//! capability table is ported; discovered descriptors are authoritative here.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelEffortLevel {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) is_default: bool,
}

pub(crate) fn runtime_effort_label(value: &str) -> String {
    match value {
        "none" => "None".to_string(),
        "minimal" => "Minimal".to_string(),
        "low" => "Low".to_string(),
        "medium" => "Medium".to_string(),
        "high" => "High".to_string(),
        "xhigh" => "Extra High".to_string(),
        "max" => "Max".to_string(),
        _ => value
            .split(|ch| ch == '-' || ch == '_' || ch == ' ')
            .filter(|segment| !segment.is_empty())
            .map(|segment| {
                let mut chars = segment.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}


fn primary_select_descriptor<'a>(descriptor: &'a Value) -> Option<&'a Value> {
    let descriptors = descriptor.get("optionDescriptors")?.as_array()?;
    descriptors.iter().find(|row| {
        row.get("type").and_then(Value::as_str) == Some("select")
            && !matches!(
                row.get("id").and_then(Value::as_str),
                Some("contextWindow") | Some("autoCompactWindow")
            )
            && row
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|options| options.len() > 1)
    })
}

/// Transport key of the runtime primary select trait. Provider adapters own
/// these ids (`variant`, `thinkingLevel`, `effort`, ...), so prefer discovery
/// over provider-specific hardcoding when descriptors are present.
pub(crate) fn runtime_primary_select_key(descriptor: Option<&Value>) -> Option<String> {
    descriptor
        .and_then(primary_select_descriptor)
        .and_then(|descriptor| descriptor.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub(crate) fn fallback_effort_levels() -> Vec<ModelEffortLevel> {
    [
        ("minimal", "Minimal"),
        ("low", "Low"),
        ("medium", "Medium"),
        ("high", "High"),
        ("max", "Max"),
    ]
    .into_iter()
    .map(|(value, label)| ModelEffortLevel {
        value: value.to_string(),
        label: label.to_string(),
        is_default: value == "medium",
    })
    .collect()
}

/// Runtime effort ladder for one descriptor. `None` means the provider did not
/// publish an authoritative ladder and the caller should use its static
/// fallback. Claude is the exception: its empty runtime ladder is meaningful.
pub(crate) fn descriptor_effort_levels(
    provider: &str,
    descriptor: &Value,
) -> Option<Vec<ModelEffortLevel>> {
    let mut descriptor_default: Option<String> = None;
    let rows = if descriptor.get("optionDescriptors").and_then(Value::as_array).is_some() {
        let Some(primary) = primary_select_descriptor(descriptor) else {
            return Some(Vec::new());
        };
        descriptor_default = primary
            .get("options")
            .and_then(Value::as_array)
            .and_then(|options| {
                options
                    .iter()
                    .find(|row| row.get("isDefault").and_then(Value::as_bool) == Some(true))
            })
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        primary
            .get("options")
            .and_then(Value::as_array)?
            .iter()
            .filter(|row| {
                provider != "claudeAgent"
                    || row.get("id").and_then(Value::as_str) != Some("default")
            })
            .filter_map(|row| {
                let value = row.get("id").and_then(Value::as_str)?.trim();
                if value.is_empty() {
                    return None;
                }
                let label = row
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| runtime_effort_label(value));
                Some((value.to_string(), label))
            })
            .collect::<Vec<_>>()
    } else {
        descriptor
            .get("supportedReasoningEfforts")?
            .as_array()?
            .iter()
            .filter(|row| {
                provider != "claudeAgent"
                    || row.get("value").and_then(Value::as_str) != Some("default")
            })
            .filter_map(|row| {
                let value = row.get("value").and_then(Value::as_str)?.trim();
                if value.is_empty() {
                    return None;
                }
                let label = row
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| runtime_effort_label(value));
                Some((value.to_string(), label))
            })
            .collect::<Vec<_>>()
    };
    if rows.is_empty() {
        // Claude's empty runtime ladder is authoritative (the model exposes no
        // effort control). Other providers keep their static fallback when the
        // runtime row merely omits/empties this legacy field.
        return (provider == "claudeAgent").then(Vec::new);
    }
    let reported_default = descriptor_default.as_deref().or_else(|| {
        descriptor
            .get("defaultReasoningEffort")
            .and_then(Value::as_str)
    });
    let reported_default = reported_default
        .map(str::trim)
        .filter(|value| !value.is_empty() && !(provider == "claudeAgent" && *value == "default"));
    let default = reported_default
        .filter(|value| rows.iter().any(|(row_value, _)| row_value == value))
        .map(str::to_string)
        .or_else(|| {
            rows.iter()
                .find(|(value, _)| value == "medium")
                .map(|(value, _)| value.clone())
        })
        .unwrap_or_else(|| rows[0].0.clone());
    Some(
        rows.into_iter()
            .map(|(value, label)| ModelEffortLevel {
                is_default: value == default,
                value,
                label,
            })
            .collect(),
    )
}


/// Provider-reported current value for the primary runtime trait. This is
/// distinct from the reset default: ACP providers can expose mutable CLI state.
pub(crate) fn descriptor_current_effort(descriptor: &Value) -> Option<String> {
    primary_select_descriptor(descriptor)?
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn effort_levels_for_model(
    provider: &str,
    descriptor: Option<&Value>,
) -> Vec<ModelEffortLevel> {
    descriptor
        .and_then(|descriptor| descriptor_effort_levels(provider, descriptor))
        .unwrap_or_else(fallback_effort_levels)
}

pub(crate) fn default_effort_index(levels: &[ModelEffortLevel]) -> usize {
    levels
        .iter()
        .position(|level| level.is_default)
        .or_else(|| levels.iter().position(|level| level.value == "medium"))
        .unwrap_or(0)
}

pub(crate) fn selected_effort_index(levels: &[ModelEffortLevel], selected: Option<&str>) -> usize {
    selected
        .and_then(|selected| levels.iter().position(|level| level.value == selected))
        .unwrap_or_else(|| default_effort_index(levels))
}

pub(crate) fn normalize_descriptor_lookup_slug(provider: &str, slug: &str) -> String {
    let normalized = crate::model_metadata::normalize_model_slug(slug, provider);
    if provider == "cursor" {
        return crate::model_metadata::normalize_cursor_model_variant_base_id(&normalized)
            .unwrap_or(normalized);
    }
    normalized
}

/// Find the exact runtime descriptor for one provider instance. Runtime
/// metadata must not leak across sibling accounts, so no provider-wide
/// fallback is intentional here.
pub(crate) fn runtime_descriptor_for_model<'a>(
    descriptors: &'a std::collections::BTreeMap<(String, String, String), Value>,
    instance_id: &str,
    provider: &str,
    model: &str,
) -> Option<&'a Value> {
    let exact_key = (
        instance_id.to_string(),
        provider.to_string(),
        model.to_string(),
    );
    if let Some(descriptor) = descriptors.get(&exact_key) {
        return Some(descriptor);
    }
    let normalized = normalize_descriptor_lookup_slug(provider, model);
    descriptors
        .iter()
        .find(|((candidate_instance, candidate_provider, candidate_slug), _)| {
            candidate_instance == instance_id
                && candidate_provider == provider
                && normalize_descriptor_lookup_slug(provider, candidate_slug) == normalized
        })
        .map(|(_, descriptor)| descriptor)
}

pub(crate) fn provider_fallback_supports_fast_mode(provider: &str) -> bool {
    matches!(provider, "codex" | "claudeAgent" | "cursor" | "devin")
}

/// Runtime discovery is authoritative for Codex, Cursor, and Devin once a
/// descriptor exists, matching upstream. Other providers keep their static
/// fallback until the static capability table is ported.
pub(crate) fn supports_fast_mode(provider: &str, descriptor: Option<&Value>) -> bool {
    if let Some(descriptor) = descriptor {
        if matches!(provider, "codex" | "cursor" | "devin") {
            return descriptor
                .get("supportsFastMode")
                .and_then(Value::as_bool)
                == Some(true);
        }
        if let Some(value) = descriptor.get("supportsFastMode").and_then(Value::as_bool) {
            return value;
        }
    }
    provider_fallback_supports_fast_mode(provider)
}
