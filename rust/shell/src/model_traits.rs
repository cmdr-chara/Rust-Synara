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


#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelTraitChoice {
    pub(crate) value: String,
    pub(crate) label: String,
    pub(crate) is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelSelectTrait {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) options: Vec<ModelTraitChoice>,
    pub(crate) runtime_current: Option<String>,
}

fn option_descriptors(descriptor: &Value) -> Option<&Vec<Value>> {
    descriptor.get("optionDescriptors")?.as_array()
}

fn select_descriptor_by_id<'a>(descriptor: &'a Value, id: &str) -> Option<&'a Value> {
    option_descriptors(descriptor)?.iter().find(|row| {
        row.get("type").and_then(Value::as_str) == Some("select")
            && row.get("id").and_then(Value::as_str) == Some(id)
    })
}

pub(crate) fn parse_select_trait(row: &Value) -> Option<ModelSelectTrait> {
    let id = row.get("id").and_then(Value::as_str)?.trim();
    if id.is_empty() {
        return None;
    }
    let options = row
        .get("options")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|choice| {
            let value = choice.get("id").and_then(Value::as_str)?.trim();
            if value.is_empty() {
                return None;
            }
            let label = choice
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(value)
                .to_string();
            Some(ModelTraitChoice {
                value: value.to_string(),
                label,
                is_default: choice.get("isDefault").and_then(Value::as_bool) == Some(true),
            })
        })
        .collect::<Vec<_>>();
    Some(ModelSelectTrait {
        id: id.to_string(),
        label: row
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id)
            .to_string(),
        options,
        runtime_current: row
            .get("currentValue")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })
}

fn legacy_context_trait(
    id: &str,
    label: &str,
    rows: &[crate::model_metadata::StaticContextOption],
) -> Option<ModelSelectTrait> {
    if rows.is_empty() {
        return None;
    }
    Some(ModelSelectTrait {
        id: id.to_string(),
        label: label.to_string(),
        options: rows
            .iter()
            .map(|row| ModelTraitChoice {
                value: row.value.to_string(),
                label: row.label.to_string(),
                is_default: row.is_default,
            })
            .collect(),
        runtime_current: None,
    })
}

/// Context/auto-compact selector for one model. Rich runtime descriptors own
/// the whole descriptor set upstream; otherwise legacy runtime context rows
/// merge with static auto-compact metadata.
pub(crate) fn context_window_trait_for_model(
    provider: &str,
    model: &str,
    descriptor: Option<&Value>,
) -> Option<ModelSelectTrait> {
    if let Some(descriptor) = descriptor {
        if option_descriptors(descriptor).is_some() {
            let row = select_descriptor_by_id(descriptor, "autoCompactWindow")
                .or_else(|| select_descriptor_by_id(descriptor, "contextWindow"))?;
            return parse_select_trait(row);
        }
    }
    let static_caps = crate::model_metadata::static_model_capabilities(provider, model);
    if !static_caps.auto_compact_window_options.is_empty() {
        return legacy_context_trait(
            "autoCompactWindow",
            "Auto-compact",
            static_caps.auto_compact_window_options,
        );
    }
    if let Some(runtime_rows) = descriptor
        .and_then(|descriptor| descriptor.get("contextWindowOptions"))
        .and_then(Value::as_array)
    {
        let options = runtime_rows
            .iter()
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
                    .unwrap_or(value)
                    .to_string();
                Some(ModelTraitChoice {
                    value: value.to_string(),
                    label,
                    is_default: row.get("isDefault").and_then(Value::as_bool) == Some(true),
                })
            })
            .collect::<Vec<_>>();
        return Some(ModelSelectTrait {
            id: "contextWindow".to_string(),
            label: "Context Window".to_string(),
            options,
            runtime_current: descriptor
                .and_then(|descriptor| descriptor.get("defaultContextWindow"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        });
    }
    legacy_context_trait(
        "contextWindow",
        "Context Window",
        static_caps.context_window_options,
    )
}

pub(crate) fn select_trait_default(trait_: &ModelSelectTrait) -> Option<String> {
    trait_
        .options
        .iter()
        .find(|choice| choice.is_default)
        .or_else(|| trait_.options.first())
        .map(|choice| choice.value.clone())
}

pub(crate) fn select_trait_value(
    trait_: &ModelSelectTrait,
    selected: Option<&str>,
) -> Option<String> {
    let valid = |value: &str| trait_.options.iter().any(|choice| choice.value == value);
    selected
        .map(str::trim)
        .filter(|value| !value.is_empty() && valid(value))
        .map(str::to_string)
        .or_else(|| {
            trait_
                .runtime_current
                .as_deref()
                .filter(|value| valid(value))
                .map(str::to_string)
        })
        .or_else(|| select_trait_default(trait_))
}

pub(crate) fn descriptor_boolean_current(descriptor: Option<&Value>, id: &str) -> Option<bool> {
    option_descriptors(descriptor?)?.iter().find_map(|row| {
        (row.get("type").and_then(Value::as_str) == Some("boolean")
            && row.get("id").and_then(Value::as_str) == Some(id))
        .then(|| row.get("currentValue").and_then(Value::as_bool))?
    })
}

pub(crate) fn descriptor_has_boolean(descriptor: Option<&Value>, id: &str) -> bool {
    descriptor
        .and_then(option_descriptors)
        .is_some_and(|rows| {
            rows.iter().any(|row| {
                row.get("type").and_then(Value::as_str) == Some("boolean")
                    && row.get("id").and_then(Value::as_str) == Some(id)
            })
        })
}

/// Boolean controls surfaced by rich descriptors are authoritative for UI
/// exposure; legacy/static support flags fill in when no rich descriptor exists.
pub(crate) fn supports_thinking_control(
    provider: &str,
    model: &str,
    descriptor: Option<&Value>,
) -> bool {
    // Rich runtime descriptors are authoritative as a set: when a provider
    // publishes them, the legacy/static generated Thinking row does not fill
    // a gap in that set.
    if descriptor.and_then(option_descriptors).is_some() {
        return descriptor_has_boolean(descriptor, "thinking");
    }
    supports_thinking_toggle(provider, model, descriptor)
}

pub(crate) fn supports_fast_control(
    provider: &str,
    model: &str,
    descriptor: Option<&Value>,
) -> bool {
    descriptor_has_boolean(descriptor, "fastMode")
        || supports_fast_mode(provider, model, descriptor)
}

pub(crate) fn supports_ultrafast_mode(provider: &str, descriptor: Option<&Value>) -> bool {
    provider == "codex"
        && descriptor
            .and_then(|descriptor| descriptor.get("supportsUltrafastMode"))
            .and_then(Value::as_bool)
            == Some(true)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DevinModelVariant {
    pub(crate) model: String,
    pub(crate) reasoning_effort: Option<String>,
    pub(crate) fast_mode: Option<bool>,
    pub(crate) thinking: Option<bool>,
    pub(crate) context_window: Option<String>,
}

fn parse_devin_model_variant(value: &Value) -> Option<DevinModelVariant> {
    let model = value.get("model").and_then(Value::as_str)?.trim();
    if model.is_empty() {
        return None;
    }
    Some(DevinModelVariant {
        model: model.to_string(),
        reasoning_effort: value
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        fast_mode: value.get("fastMode").and_then(Value::as_bool),
        thinking: value.get("thinking").and_then(Value::as_bool),
        context_window: value
            .get("contextWindow")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    })
}

pub(crate) fn devin_model_variants(
    model: &str,
    descriptor: Option<&Value>,
) -> Vec<DevinModelVariant> {
    if let Some(rows) = descriptor
        .and_then(|descriptor| descriptor.get("modelVariants"))
        .and_then(Value::as_array)
    {
        // A present runtime matrix is authoritative even when empty; only an
        // absent matrix falls back to the static SWE fast variants upstream.
        return rows.iter().filter_map(parse_devin_model_variant).collect();
    }
    match crate::model_metadata::normalize_model_slug(model, "devin").as_str() {
        "swe-1-6" => vec![
            DevinModelVariant {
                model: "swe-1-6".to_string(),
                reasoning_effort: None,
                fast_mode: Some(false),
                thinking: None,
                context_window: None,
            },
            DevinModelVariant {
                model: "swe-1-6-fast".to_string(),
                reasoning_effort: None,
                fast_mode: Some(true),
                thinking: None,
                context_window: None,
            },
        ],
        "swe-1-7" => vec![
            DevinModelVariant {
                model: "swe-1-7".to_string(),
                reasoning_effort: None,
                fast_mode: Some(false),
                thinking: None,
                context_window: None,
            },
            DevinModelVariant {
                model: "swe-1-7-lightning".to_string(),
                reasoning_effort: None,
                fast_mode: Some(true),
                thinking: None,
                context_window: None,
            },
        ],
        _ => Vec::new(),
    }
}

/// Resolve Devin's abstract trait matrix to the concrete model id, following
/// the upstream shared helper. Runtime variant matrices win over the small
/// static SWE fast-variant table.
pub(crate) fn resolve_devin_model_variant(
    model: &str,
    descriptor: Option<&Value>,
    explicit_variant: Option<&str>,
    reasoning_effort: Option<&str>,
    fast_mode: Option<bool>,
    thinking: Option<bool>,
    context_window: Option<&str>,
) -> Option<String> {
    let variants = devin_model_variants(model, descriptor);
    let explicit_variant = explicit_variant
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if variants.is_empty() {
        return explicit_variant;
    }

    let maps_reasoning_effort = reasoning_effort.is_some()
        && variants.iter().any(|variant| variant.reasoning_effort.is_some());
    let maps_fast_mode = fast_mode.is_some()
        && variants.iter().any(|variant| variant.fast_mode.is_some());
    let maps_thinking = thinking.is_some()
        && variants.iter().any(|variant| variant.thinking.is_some());
    let maps_context_window = context_window.is_some()
        && variants.iter().any(|variant| variant.context_window.is_some());
    if !maps_reasoning_effort && !maps_fast_mode && !maps_thinking && !maps_context_window {
        return explicit_variant;
    }

    let effective_reasoning_effort = reasoning_effort
        .map(str::to_string)
        .or_else(|| {
            descriptor
                .and_then(|descriptor| descriptor.get("defaultReasoningEffort"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let effective_context_window = context_window
        .map(str::to_string)
        .or_else(|| {
            descriptor
                .and_then(|descriptor| descriptor.get("defaultContextWindow"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        });
    let effective_thinking = thinking.or_else(|| {
        (descriptor
            .and_then(|descriptor| descriptor.get("supportsThinkingToggle"))
            .and_then(Value::as_bool)
            == Some(true))
        .then_some(true)
    });

    let matches = |variant: &DevinModelVariant| {
        if let Some(effort) = effective_reasoning_effort.as_deref() {
            if variant.reasoning_effort.as_deref() != Some(effort) {
                return false;
            }
        }
        if let Some(context) = effective_context_window.as_deref() {
            if variant.context_window.as_deref() != Some(context) {
                return false;
            }
        }
        if fast_mode == Some(true) && variant.fast_mode != Some(true) {
            return false;
        }
        if fast_mode != Some(true) && variant.fast_mode == Some(true) {
            return false;
        }
        if let (Some(expected), Some(actual)) = (effective_thinking, variant.thinking) {
            return actual == expected;
        }
        true
    };
    let preferred = variants
        .iter()
        .filter(|variant| matches(variant))
        .collect::<Vec<_>>();
    let with_default_context = if context_window.is_none() && effective_context_window.is_some() {
        preferred
            .iter()
            .copied()
            .filter(|variant| variant.context_window == effective_context_window)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    with_default_context
        .first()
        .or_else(|| preferred.first())
        .map(|variant| variant.model.clone())
}

/// Cursor encodes fast/thinking state in expanded variant ids or bracket
/// parameters. Normalized catalog rows usually hide those suffixes, but runtime
/// descriptors can still carry them.
pub(crate) fn cursor_boolean_model_parameter(model: &str, key: &str) -> Option<bool> {
    let slug = model.trim().to_lowercase();
    let bracket = slug.rsplit_once('[').and_then(|(_, tail)| tail.strip_suffix(']'));
    if let Some(parameters) = bracket {
        for part in parameters.split(',') {
            let Some((name, value)) = part.split_once('=') else {
                continue;
            };
            if name.trim() == key {
                return match value.trim().to_ascii_lowercase().as_str() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                };
            }
        }
        return None;
    }
    if key == "fast" && slug.ends_with("-fast") {
        return Some(true);
    }
    if key == "thinking" && slug.contains("-thinking") {
        return Some(true);
    }
    None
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
