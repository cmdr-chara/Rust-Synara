//! Runtime-aware model trait helpers mirrored from the upstream composer.
//! Runtime descriptors override the static startup capability table using the
//! same provider-specific precedence as upstream.

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelEffortLevel {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) is_default: bool,
    pub(crate) control: crate::model_metadata::StaticEffortControl,
    pub(crate) api_effort_value: Option<String>,
    pub(crate) description: Option<String>,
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

fn static_effort_levels(provider: &str, model: &str) -> Vec<ModelEffortLevel> {
    crate::model_metadata::static_model_capabilities(provider, model)
        .efforts
        .iter()
        .map(|level| ModelEffortLevel {
            value: level.value.to_string(),
            label: level.label.to_string(),
            is_default: level.is_default,
            control: level.control,
            api_effort_value: level.api_effort_value.map(str::to_string),
            description: level.description.map(str::to_string),
        })
        .collect()
}

/// Runtime effort ladder for one descriptor. `None` means the provider did not
/// publish an authoritative ladder and the caller should use its static
/// fallback. Claude is the exception: its empty runtime ladder is meaningful.
pub(crate) fn descriptor_effort_levels(
    provider: &str,
    model: &str,
    descriptor: &Value,
) -> Option<Vec<ModelEffortLevel>> {
    let mut descriptor_default: Option<String> = None;
    let option_descriptor_mode = descriptor
        .get("optionDescriptors")
        .and_then(Value::as_array)
        .is_some();
    let runtime_prompt_injected_values = if option_descriptor_mode {
        primary_select_descriptor(descriptor)
            .and_then(|primary| primary.get("promptInjectedValues"))
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let rows = if option_descriptor_mode {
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
                let description = row
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_string);
                Some((value.to_string(), label, description))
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
                let description = row
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_string);
                Some((value.to_string(), label, description))
            })
            .collect::<Vec<_>>()
    };
    if rows.is_empty() {
        // Rich option descriptors are authoritative even when they contain no
        // primary select. Claude's empty legacy ladder is authoritative too;
        // other empty legacy rows keep their static fallback upstream.
        return (option_descriptor_mode || provider == "claudeAgent").then(Vec::new);
    }
    let legacy_runtime_values = descriptor
        .get("supportedReasoningEfforts")
        .and_then(Value::as_array)
        .map(|efforts| {
            efforts
                .iter()
                .filter_map(|row| row.get("value").and_then(Value::as_str))
                .map(str::trim)
                .filter(|value| !value.is_empty() && *value != "default")
                .map(str::to_string)
                .collect::<Vec<_>>()
        });
    let legacy_default = descriptor
        .get("defaultReasoningEffort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && !(provider == "claudeAgent" && *value == "default"));
    let static_capabilities = crate::model_metadata::static_model_capabilities(provider, model);
    let static_default = static_capabilities
        .efforts
        .iter()
        .find(|level| level.is_default)
        .map(|level| level.value);
    // Legacy runtime rows merge their reported/static default upstream. Rich
    // option descriptors instead own their explicit `isDefault`; only Claude's
    // compatibility path injects the legacy default into older descriptors.
    let default = if option_descriptor_mode {
        descriptor_default
            .filter(|value| rows.iter().any(|(row_value, ..)| row_value == value))
            .or_else(|| {
                if provider != "claudeAgent" || legacy_runtime_values.is_none() {
                    return None;
                }
                let runtime_default = legacy_default.or_else(|| {
                    static_default.filter(|value| {
                        legacy_runtime_values
                            .as_ref()
                            .is_some_and(|values| values.iter().any(|row| row == value))
                    })
                });
                runtime_default
                    .filter(|value| rows.iter().any(|(row_value, ..)| row_value == value))
                    .map(str::to_string)
            })
    } else {
        legacy_default
            .filter(|value| rows.iter().any(|(row_value, ..)| row_value == value))
            .map(str::to_string)
            .or_else(|| {
                static_default
                    .filter(|value| rows.iter().any(|(row_value, ..)| row_value == value))
                    .map(str::to_string)
            })
    };
    Some(
        rows.into_iter()
            .map(|(value, label, description)| {
                let static_level = static_capabilities
                    .efforts
                    .iter()
                    .find(|level| level.value == value);
                let control = if runtime_prompt_injected_values
                    .iter()
                    .any(|injected| *injected == value.as_str())
                {
                    crate::model_metadata::StaticEffortControl::PromptPrefix
                } else {
                    static_level
                        .map(|level| level.control)
                        .unwrap_or(crate::model_metadata::StaticEffortControl::ApiEffort)
                };
                ModelEffortLevel {
                    is_default: default.as_deref() == Some(value.as_str()),
                    value,
                    label,
                    control,
                    api_effort_value: static_level
                        .and_then(|level| level.api_effort_value)
                        .map(str::to_string),
                    description,
                }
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
    model: &str,
    descriptor: Option<&Value>,
) -> Vec<ModelEffortLevel> {
    descriptor
        .and_then(|descriptor| descriptor_effort_levels(provider, model, descriptor))
        .unwrap_or_else(|| static_effort_levels(provider, model))
}

pub(crate) fn default_effort_index(levels: &[ModelEffortLevel]) -> usize {
    levels.iter().position(|level| level.is_default).unwrap_or(0)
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

/// Runtime discovery is authoritative for Codex, Cursor, and Devin once a
/// descriptor exists. Claude accepts an explicit runtime override; every other
/// provider keeps its static capability, matching upstream.
pub(crate) fn supports_fast_mode(provider: &str, model: &str, descriptor: Option<&Value>) -> bool {
    let static_support = crate::model_metadata::static_model_capabilities(provider, model)
        .supports_fast_mode;
    if let Some(descriptor) = descriptor {
        if matches!(provider, "codex" | "cursor" | "devin") {
            return descriptor
                .get("supportsFastMode")
                .and_then(Value::as_bool)
                == Some(true);
        }
        if provider == "claudeAgent" {
            return descriptor
                .get("supportsFastMode")
                .and_then(Value::as_bool)
                .unwrap_or(static_support);
        }
    }
    static_support
}

pub(crate) fn supports_thinking_toggle(
    provider: &str,
    model: &str,
    descriptor: Option<&Value>,
) -> bool {
    descriptor
        .and_then(|descriptor| descriptor.get("supportsThinkingToggle"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            crate::model_metadata::static_model_capabilities(provider, model)
                .supports_thinking_toggle
        })
}
