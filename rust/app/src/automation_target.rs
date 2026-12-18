//! Live provider/model target validation for gateway automations, ported from
//! upstream `agentGateway/targetResolver.ts`. It validates provider
//! availability and instances, discovered catalogs and per-provider options,
//! Claude alias resolution, and returns structured gateway target errors.

use serde_json::{Map, Value, json};
use std::collections::HashMap;

#[cfg(unix)]
pub(crate) mod external_catalog;

pub(crate) const PROVIDER_KINDS: &[&str] = &[
    "codex",
    "claudeAgent",
    "cursor",
    "antigravity",
    "grok",
    "droid",
    "opencode",
    "pi",
    "devin",
    "omp",
];

const CODEX_REASONING_EFFORT_OPTIONS: &[&str] = &["low", "medium", "high", "xhigh"];
const CLAUDE_CODE_EFFORT_OPTIONS: &[&str] = &[
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultrathink",
    "ultracode",
];
const PI_THINKING_LEVEL_OPTIONS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const OMP_THINKING_LEVEL_OPTIONS: &[&str] = &[
    "off", "auto", "minimal", "low", "medium", "high", "xhigh", "max",
];
const GROK_REASONING_EFFORT_OPTIONS: &[&str] = &["none", "low", "medium", "high", "xhigh"];
const DROID_REASONING_EFFORT_OPTIONS: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
];
const DISCOVERED_EFFORT_OPTION_IDS: &[&str] = &[
    "reasoningEffort",
    "effort",
    "thinkingLevel",
    "thinkingBudget",
    "variant",
];

pub(crate) type DiscoveryFn<'a> =
    dyn Fn(&str, Option<&str>, Option<&str>) -> Result<Value, String> + 'a;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GatewayTargetError {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl GatewayTargetError {
    fn new(code: &'static str, message: impl Into<String>, details: Value) -> Self {
        Self {
            code,
            message: message.into(),
            details,
        }
    }

    pub(crate) fn envelope(&self) -> Value {
        json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "details": self.details,
            }
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProviderInstanceAvailability {
    pub instance_id: String,
    pub display_name: String,
    pub is_default: bool,
    pub enabled: bool,
    pub available: Option<bool>,
    pub auth_status: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct ProviderAvailability {
    pub enabled: bool,
    pub available: Option<bool>,
    pub auth_status: Option<String>,
    pub message: Option<String>,
    pub instances: Option<Vec<ProviderInstanceAvailability>>,
}

pub(crate) fn canonical_provider_driver(provider: &str) -> String {
    if provider == "claude" {
        "claudeAgent".to_string()
    } else {
        provider.to_string()
    }
}

pub(crate) fn load_provider_availabilities(
    settings: &Value,
    statuses: &[Value],
) -> HashMap<String, ProviderAvailability> {
    let mut status_by_instance: HashMap<(String, String), &Value> = HashMap::new();
    for status in statuses {
        let driver = status
            .get("driver")
            .and_then(Value::as_str)
            .or_else(|| status.get("provider").and_then(Value::as_str))
            .map(canonical_provider_driver)
            .unwrap_or_default();
        if !PROVIDER_KINDS.contains(&driver.as_str()) {
            continue;
        }
        let instance_id = match status.get("instanceId") {
            Some(Value::String(value)) => value.clone(),
            _ => status
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(driver.as_str())
                .to_string(),
        };
        status_by_instance.insert((driver, instance_id), status);
    }
    let derived = crate::provider_instances::derive_instances(settings);
    let mut availabilities = HashMap::new();
    for provider in PROVIDER_KINDS {
        let enabled = settings
            .get("providers")
            .and_then(|providers| providers.get(*provider))
            .and_then(|config| config.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let instances: Vec<ProviderInstanceAvailability> = derived
            .iter()
            .filter(|instance| instance.driver == *provider)
            .map(|instance| {
                let status = status_by_instance
                    .get(&(instance.driver.clone(), instance.instance_id.clone()));
                ProviderInstanceAvailability {
                    instance_id: instance.instance_id.clone(),
                    display_name: instance.display_name.clone(),
                    is_default: instance.is_default,
                    enabled: instance.enabled,
                    available: status
                        .and_then(|status| status.get("available").and_then(Value::as_bool)),
                    auth_status: status
                        .and_then(|status| status.get("authStatus").and_then(Value::as_str))
                        .map(str::to_string),
                }
            })
            .collect();
        let default_status =
            status_by_instance.get(&((*provider).to_string(), (*provider).to_string()));
        availabilities.insert(
            (*provider).to_string(),
            ProviderAvailability {
                enabled,
                available: default_status
                    .and_then(|status| status.get("available").and_then(Value::as_bool)),
                auth_status: default_status
                    .and_then(|status| status.get("authStatus").and_then(Value::as_str))
                    .map(str::to_string),
                message: default_status
                    .and_then(|status| status.get("message").and_then(Value::as_str))
                    .filter(|message| !message.is_empty())
                    .map(str::to_string),
                instances: Some(instances),
            },
        );
    }
    availabilities
}

#[derive(Clone, Copy)]
enum OptionValidation {
    Effort,
    BooleanCapability(&'static str),
    ContextWindow,
    Ultrafast,
    NonEmptyString,
}

#[derive(Clone, Copy)]
struct OptionRuleSpec {
    key: &'static str,
    allowed_values: &'static [&'static str],
    validation: OptionValidation,
}

fn rule(
    key: &'static str,
    allowed_values: &'static [&'static str],
    validation: OptionValidation,
) -> Option<OptionRuleSpec> {
    Some(OptionRuleSpec {
        key,
        allowed_values,
        validation,
    })
}

fn option_rule_spec(provider: &str, option_id: &str) -> Option<OptionRuleSpec> {
    match provider {
        "codex" => match option_id {
            "reasoningEffort" => rule(
                "reasoningEffort",
                CODEX_REASONING_EFFORT_OPTIONS,
                OptionValidation::Effort,
            ),
            "fastMode" => rule(
                "fastMode",
                &[],
                OptionValidation::BooleanCapability("supportsFastMode"),
            ),
            "serviceTier" => rule("serviceTier", &[], OptionValidation::Ultrafast),
            _ => None,
        },
        "cursor" => match option_id {
            "reasoningEffort" => rule(
                "reasoningEffort",
                CODEX_REASONING_EFFORT_OPTIONS,
                OptionValidation::Effort,
            ),
            "fastMode" => rule(
                "fastMode",
                &[],
                OptionValidation::BooleanCapability("supportsFastMode"),
            ),
            "thinking" => rule(
                "thinking",
                &[],
                OptionValidation::BooleanCapability("supportsThinkingToggle"),
            ),
            "contextWindow" => rule("contextWindow", &[], OptionValidation::ContextWindow),
            _ => None,
        },
        "grok" => match option_id {
            "reasoningEffort" => rule(
                "reasoningEffort",
                GROK_REASONING_EFFORT_OPTIONS,
                OptionValidation::Effort,
            ),
            _ => None,
        },
        "droid" => match option_id {
            "reasoningEffort" => rule(
                "reasoningEffort",
                DROID_REASONING_EFFORT_OPTIONS,
                OptionValidation::Effort,
            ),
            _ => None,
        },
        "claudeAgent" => match option_id {
            "effort" => rule(
                "effort",
                CLAUDE_CODE_EFFORT_OPTIONS,
                OptionValidation::Effort,
            ),
            "fastMode" => rule(
                "fastMode",
                &[],
                OptionValidation::BooleanCapability("supportsFastMode"),
            ),
            "thinking" => rule(
                "thinking",
                &[],
                OptionValidation::BooleanCapability("supportsThinkingToggle"),
            ),
            "autoCompactWindow" => rule("autoCompactWindow", &[], OptionValidation::ContextWindow),
            "contextWindow" => rule("contextWindow", &[], OptionValidation::ContextWindow),
            _ => None,
        },
        "pi" => match option_id {
            "thinkingLevel" => rule(
                "thinkingLevel",
                PI_THINKING_LEVEL_OPTIONS,
                OptionValidation::Effort,
            ),
            _ => None,
        },
        "omp" => match option_id {
            "thinkingLevel" => rule(
                "thinkingLevel",
                OMP_THINKING_LEVEL_OPTIONS,
                OptionValidation::Effort,
            ),
            _ => None,
        },
        "antigravity" => match option_id {
            "reasoningEffort" => rule("reasoningEffort", &[], OptionValidation::Effort),
            _ => None,
        },
        "opencode" => match option_id {
            "variant" => rule("variant", &[], OptionValidation::Effort),
            "agent" => rule("agent", &[], OptionValidation::NonEmptyString),
            _ => None,
        },
        "devin" => match option_id {
            "fastMode" => rule(
                "fastMode",
                &[],
                OptionValidation::BooleanCapability("supportsFastMode"),
            ),
            "thinking" => rule(
                "thinking",
                &[],
                OptionValidation::BooleanCapability("supportsThinkingToggle"),
            ),
            "contextWindow" => rule("contextWindow", &[], OptionValidation::ContextWindow),
            "reasoningEffort" => rule("reasoningEffort", &[], OptionValidation::Effort),
            "modelVariant" => rule("modelVariant", &[], OptionValidation::NonEmptyString),
            _ => None,
        },
        _ => None,
    }
}

fn js_value_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(unsigned) = number.as_u64() {
                unsigned.to_string()
            } else if let Some(float) = number.as_f64() {
                if float.is_finite()
                    && float.fract() == 0.0
                    && float.abs() < 9_007_199_254_740_992.0
                {
                    format!("{}", float as i64)
                } else {
                    number.to_string()
                }
            } else {
                number.to_string()
            }
        }
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn normalized_effort_value(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(js_value_string(&Value::Number(number.clone()))),
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

fn target_provider(target: &Value) -> &str {
    target.get("provider").and_then(Value::as_str).unwrap_or("")
}

fn target_model(target: &Value) -> &str {
    target.get("model").and_then(Value::as_str).unwrap_or("")
}

fn unavailable_option_error(
    target: &Value,
    option: &str,
    available: Option<Vec<String>>,
) -> GatewayTargetError {
    let provider = target_provider(target);
    let model = target_model(target);
    let available_values = available.unwrap_or_default();
    let suffix = if available_values.is_empty() {
        String::new()
    } else {
        format!(" Available values: {}.", available_values.join(", "))
    };
    GatewayTargetError::new(
        "model_option_unavailable",
        format!("Option \"{option}\" is not available for {provider}/{model}.{suffix}"),
        json!({
            "provider": provider,
            "model": model,
            "option": option,
            "available": available_values,
        }),
    )
}

fn allowed_strings(spec: &OptionRuleSpec) -> Vec<String> {
    spec.allowed_values
        .iter()
        .map(|value| (*value).to_string())
        .collect()
}

fn validate_options_without_catalog(target: &Value) -> Result<(), GatewayTargetError> {
    let provider = target_provider(target);
    let Some(options) = target.get("options").and_then(Value::as_object) else {
        return Ok(());
    };
    for (option_id, value) in options {
        let Some(spec) = option_rule_spec(provider, option_id) else {
            return Err(unavailable_option_error(target, option_id, None));
        };
        match spec.validation {
            OptionValidation::Effort => {
                let available = allowed_strings(&spec);
                let effort = normalized_effort_value(value);
                if effort
                    .as_deref()
                    .is_none_or(|value| !available.iter().any(|entry| entry == value))
                {
                    return Err(unavailable_option_error(
                        target,
                        effort.as_deref().unwrap_or(option_id),
                        Some(available),
                    ));
                }
            }
            OptionValidation::BooleanCapability(_) => {
                if !value.is_boolean() || value.as_bool() == Some(true) {
                    return Err(unavailable_option_error(target, option_id, None));
                }
            }
            OptionValidation::Ultrafast | OptionValidation::ContextWindow => {
                return Err(unavailable_option_error(target, option_id, None));
            }
            OptionValidation::NonEmptyString => {
                if !value.as_str().is_some_and(|text| !text.trim().is_empty()) {
                    return Err(unavailable_option_error(target, option_id, None));
                }
            }
        }
    }
    Ok(())
}

fn descriptor_option<'a>(descriptor: &'a Value, option_id: &str) -> Option<&'a Value> {
    descriptor
        .get("optionDescriptors")
        .and_then(Value::as_array)?
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(option_id))
}

fn descriptor_option_ids(option: &Value) -> Vec<String> {
    option
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn validate_discovered_descriptor_option(
    target: &Value,
    descriptor: &Value,
    option_id: &str,
    value: &Value,
) -> Result<(), GatewayTargetError> {
    if let Some(advertised) = descriptor_option(descriptor, option_id) {
        match advertised.get("type").and_then(Value::as_str) {
            Some("select") => {
                let available = descriptor_option_ids(advertised);
                let rendered = js_value_string(value);
                if available.iter().any(|entry| entry == &rendered) {
                    return Ok(());
                }
                return Err(unavailable_option_error(target, &rendered, Some(available)));
            }
            Some("boolean") if value.is_boolean() => return Ok(()),
            _ => {}
        }
    }
    Err(unavailable_option_error(target, option_id, None))
}

fn validate_effort_option(
    target: &Value,
    descriptor: &Value,
    spec: &OptionRuleSpec,
    value: &Value,
) -> Result<(), GatewayTargetError> {
    let Some(effort) = normalized_effort_value(value) else {
        return Err(unavailable_option_error(target, spec.key, None));
    };
    let advertised_efforts: Option<Vec<String>> = descriptor
        .get("supportedReasoningEfforts")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    entry
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        });
    if let Some(advertised) = &advertised_efforts
        && !advertised.is_empty()
        && !advertised.iter().any(|entry| entry == &effort)
    {
        return Err(unavailable_option_error(
            target,
            &effort,
            Some(advertised.clone()),
        ));
    }
    let effort_descriptors: Vec<&Value> = descriptor
        .get("optionDescriptors")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter(|option| {
                    option.get("type").and_then(Value::as_str) == Some("select")
                        && option
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| DISCOVERED_EFFORT_OPTION_IDS.contains(&id))
                })
                .collect()
        })
        .unwrap_or_default();
    for option in &effort_descriptors {
        let available = descriptor_option_ids(option);
        if !available.iter().any(|entry| entry == &effort) {
            return Err(unavailable_option_error(target, &effort, Some(available)));
        }
    }
    if advertised_efforts
        .as_ref()
        .is_none_or(|entries| entries.is_empty())
        && effort_descriptors.is_empty()
    {
        let available = allowed_strings(spec);
        if !available.iter().any(|entry| entry == &effort) {
            return Err(unavailable_option_error(target, &effort, Some(available)));
        }
    }
    Ok(())
}

fn validate_known_provider_option(
    target: &Value,
    descriptor: &Value,
    spec: &OptionRuleSpec,
    value: &Value,
) -> Result<(), GatewayTargetError> {
    match spec.validation {
        OptionValidation::Effort => validate_effort_option(target, descriptor, spec, value),
        OptionValidation::BooleanCapability(capability) => {
            if !value.is_boolean() {
                return Err(unavailable_option_error(target, spec.key, None));
            }
            if value.as_bool() == Some(true)
                && descriptor.get(capability).and_then(Value::as_bool) != Some(true)
            {
                return Err(unavailable_option_error(target, spec.key, None));
            }
            Ok(())
        }
        OptionValidation::Ultrafast => {
            if value.as_str() != Some("ultrafast")
                || descriptor
                    .get("supportsUltrafastMode")
                    .and_then(Value::as_bool)
                    != Some(true)
            {
                return Err(unavailable_option_error(target, spec.key, None));
            }
            Ok(())
        }
        OptionValidation::ContextWindow => {
            let available: Vec<String> = descriptor
                .get("contextWindowOptions")
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry.get("value").map(js_value_string))
                        .collect()
                })
                .unwrap_or_default();
            let rendered = js_value_string(value);
            if available.iter().any(|entry| entry == &rendered) {
                return Ok(());
            }
            let option_id = if target_provider(target) == "claudeAgent"
                && spec.key == "contextWindow"
                && descriptor_option(descriptor, "autoCompactWindow").is_some()
            {
                "autoCompactWindow"
            } else {
                spec.key
            };
            validate_discovered_descriptor_option(target, descriptor, option_id, value)
        }
        OptionValidation::NonEmptyString => {
            if !value.as_str().is_some_and(|text| !text.trim().is_empty()) {
                return Err(unavailable_option_error(target, spec.key, None));
            }
            if descriptor_option(descriptor, spec.key).is_some() {
                validate_discovered_descriptor_option(target, descriptor, spec.key, value)
            } else {
                Ok(())
            }
        }
    }
}

fn validate_advertised_option(
    target: &Value,
    descriptor: &Value,
) -> Result<(), GatewayTargetError> {
    let provider = target_provider(target);
    let Some(options) = target.get("options").and_then(Value::as_object) else {
        return Ok(());
    };
    for (option_id, value) in options {
        if let Some(spec) = option_rule_spec(provider, option_id) {
            validate_known_provider_option(target, descriptor, &spec, value)?;
        } else {
            validate_discovered_descriptor_option(target, descriptor, option_id, value)?;
        }
    }
    Ok(())
}

pub(crate) fn provider_default_model(provider: &str) -> Option<&'static str> {
    match provider {
        "codex" => Some("gpt-6-astra"),
        "claudeAgent" => Some("claude-sonnet-5"),
        "cursor" => Some("auto"),
        "devin" => Some("adaptive"),
        "antigravity" => Some("Gemini 3.5 Flash"),
        "grok" => Some("grok-4.6"),
        "droid" => Some("claude-opus-4-8"),
        "opencode" => Some("openai/gpt-5"),
        "pi" | "omp" => None,
        _ => None,
    }
}

struct ProviderCatalog {
    default_model: Option<&'static str>,
    models: Vec<Value>,
    enabled: bool,
    available: bool,
    auth_status: Option<String>,
    error: Option<String>,
}

fn load_provider_catalog(
    provider: &str,
    availability: Option<&ProviderAvailability>,
    instance_id: Option<&str>,
    cwd: Option<&str>,
    discovery: &DiscoveryFn<'_>,
) -> ProviderCatalog {
    let default_model = provider_default_model(provider);
    let selected_instance = instance_id.and_then(|requested| {
        availability
            .and_then(|availability| availability.instances.as_ref())
            .and_then(|instances| {
                instances
                    .iter()
                    .find(|instance| instance.instance_id == requested)
            })
    });
    let discovery_instance_id = instance_id.map(str::to_string).or_else(|| {
        availability
            .and_then(|availability| availability.instances.as_ref())
            .and_then(|instances| instances.iter().find(|instance| instance.is_default))
            .map(|instance| instance.instance_id.clone())
    });
    let (enabled, available, auth_status, message) = match selected_instance {
        Some(instance) => (
            instance.enabled,
            instance.available,
            instance.auth_status.clone(),
            None,
        ),
        None => match availability {
            Some(availability) => (
                availability.enabled,
                availability.available,
                availability.auth_status.clone(),
                availability.message.clone(),
            ),
            None => (true, None, None, None),
        },
    };
    let unavailable_reason = if !enabled {
        Some(format!(
            "Provider \"{provider}\" is disabled in Synara settings."
        ))
    } else if available == Some(false) {
        Some(
            message
                .clone()
                .unwrap_or_else(|| format!("Provider \"{provider}\" is not available.")),
        )
    } else if auth_status.as_deref() == Some("unauthenticated") {
        Some(
            message
                .clone()
                .unwrap_or_else(|| format!("Provider \"{provider}\" is not authenticated.")),
        )
    } else {
        None
    };
    if let Some(reason) = unavailable_reason {
        return ProviderCatalog {
            default_model,
            models: Vec::new(),
            enabled,
            available: false,
            auth_status,
            error: Some(reason),
        };
    }
    let cwd = cwd.filter(|value| !value.is_empty());
    match discovery(provider, discovery_instance_id.as_deref(), cwd) {
        Ok(result) => {
            let models = result
                .get("models")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let available = !models.is_empty() || default_model.is_some();
            ProviderCatalog {
                default_model,
                models,
                enabled: true,
                available,
                auth_status,
                error: None,
            }
        }
        Err(error) => ProviderCatalog {
            default_model,
            models: Vec::new(),
            enabled: true,
            available: default_model.is_some(),
            auth_status,
            error: Some(error),
        },
    }
}

fn get_claude_context_window_suffix(model: &str) -> Option<String> {
    let body = model.strip_suffix(']')?;
    let start = body.rfind('[')?;
    let suffix = &body[start + 1..];
    if suffix.is_empty() || suffix.contains(']') {
        return None;
    }
    Some(suffix.to_ascii_lowercase())
}

fn strip_claude_context_window_suffix(model: &str) -> &str {
    if let Some(body) = model.strip_suffix(']')
        && let Some(start) = body.rfind('[')
        && !body[start + 1..].is_empty()
        && !body[start + 1..].contains(']')
    {
        return &model[..start];
    }
    model
}

fn build_claude_target(input: &Value, descriptor: Option<&Value>) -> Value {
    let mut target = Map::new();
    target.insert("provider".into(), json!("claudeAgent"));
    if let Some(instance_id) = input.get("instanceId") {
        target.insert("instanceId".into(), instance_id.clone());
    }
    if let Some(model) = input.get("model") {
        target.insert("model".into(), model.clone());
    }
    if let Some(options) = input.get("options") {
        target.insert("options".into(), options.clone());
    }
    if let Some(supports_auto_mode) = descriptor.and_then(|model| model.get("supportsAutoMode")) {
        target.insert("supportsAutoMode".into(), supports_auto_mode.clone());
    }
    Value::Object(target)
}

pub(crate) fn resolve_agent_gateway_target(
    target: &Value,
    availability: Option<&ProviderAvailability>,
    cwd: Option<&str>,
    discovery: &DiscoveryFn<'_>,
) -> Result<Value, GatewayTargetError> {
    let provider = target_provider(target).to_string();
    let requested_instance = target
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut target_availability = availability.cloned();
    if let (Some(requested), Some(instances)) = (
        requested_instance.as_deref(),
        availability.and_then(|availability| availability.instances.as_ref()),
    ) {
        let Some(selected) = instances
            .iter()
            .find(|instance| instance.instance_id == requested)
        else {
            return Err(GatewayTargetError::new(
                "provider_unavailable",
                format!(
                    "Provider instance \"{requested}\" is not configured for provider \"{provider}\". Choose an instance from synara_capabilities providers[].instances[]."
                ),
                json!({
                    "provider": provider,
                    "instanceId": requested,
                    "availableInstanceIds": instances.iter().map(|instance| instance.instance_id.clone()).collect::<Vec<_>>(),
                }),
            ));
        };
        if !selected.enabled {
            return Err(GatewayTargetError::new(
                "provider_unavailable",
                format!("Provider instance \"{requested}\" is disabled in Synara settings."),
                json!({ "provider": provider, "instanceId": requested }),
            ));
        }
        target_availability = Some(ProviderAvailability {
            enabled: selected.enabled,
            available: selected.available,
            auth_status: selected.auth_status.clone(),
            message: None,
            instances: Some(instances.clone()),
        });
    }
    let catalog = load_provider_catalog(
        &provider,
        target_availability.as_ref(),
        requested_instance.as_deref(),
        cwd,
        discovery,
    );
    if !catalog.available {
        let mut details = Map::new();
        details.insert("provider".into(), json!(provider));
        details.insert("enabled".into(), json!(catalog.enabled));
        if let Some(auth_status) = &catalog.auth_status {
            details.insert("authStatus".into(), json!(auth_status));
        }
        return Err(GatewayTargetError::new(
            "provider_unavailable",
            catalog
                .error
                .clone()
                .unwrap_or_else(|| format!("Provider \"{provider}\" is unavailable.")),
            Value::Object(details),
        ));
    }
    let model = target_model(target).to_string();
    let exact_descriptor = catalog
        .models
        .iter()
        .find(|descriptor| descriptor.get("slug").and_then(Value::as_str) == Some(model.as_str()));
    let resolved_claude_descriptors: Vec<&Value> =
        if exact_descriptor.is_none() && provider == "claudeAgent" {
            catalog
                .models
                .iter()
                .filter(|descriptor| {
                    descriptor.get("slug").and_then(Value::as_str) != Some("default")
                        && descriptor
                            .get("resolvedModel")
                            .and_then(Value::as_str)
                            .is_some_and(|resolved| !resolved.is_empty())
                })
                .collect()
        } else {
            Vec::new()
        };
    let exact_resolved: Vec<&Value> = resolved_claude_descriptors
        .iter()
        .copied()
        .filter(|descriptor| {
            descriptor.get("resolvedModel").and_then(Value::as_str) == Some(model.as_str())
        })
        .collect();
    let unqualified_resolved: Vec<&Value> = if get_claude_context_window_suffix(&model).is_none() {
        resolved_claude_descriptors
            .iter()
            .copied()
            .filter(|descriptor| {
                descriptor
                    .get("resolvedModel")
                    .and_then(Value::as_str)
                    .is_some_and(|resolved| strip_claude_context_window_suffix(resolved) == model)
            })
            .collect()
    } else {
        Vec::new()
    };
    let resolved_matches = if exact_resolved.is_empty() {
        &unqualified_resolved
    } else {
        &exact_resolved
    };
    let descriptor = exact_descriptor.or_else(|| {
        if resolved_matches.len() == 1 {
            Some(resolved_matches[0])
        } else {
            None
        }
    });
    let normalized_target = if provider == "claudeAgent" {
        build_claude_target(target, descriptor)
    } else {
        target.clone()
    };
    if !catalog.models.is_empty() && descriptor.is_none() {
        let available_models: Vec<Value> = catalog
            .models
            .iter()
            .filter_map(|descriptor| descriptor.get("slug").cloned())
            .collect();
        return Err(GatewayTargetError::new(
            "model_unavailable",
            format!(
                "Model \"{model}\" is not available for {provider}. Use an exact slug from synara_capabilities."
            ),
            json!({
                "provider": provider,
                "requestedModel": model,
                "availableModels": available_models,
            }),
        ));
    }
    if catalog.models.is_empty() {
        let Some(default_model) = catalog.default_model else {
            let mut details = Map::new();
            details.insert("provider".into(), json!(provider));
            if let Some(error) = &catalog.error {
                details.insert("discoveryError".into(), json!(error));
            }
            return Err(GatewayTargetError::new(
                "provider_unavailable",
                format!(
                    "Provider \"{provider}\" has no available model catalog or configured default."
                ),
                Value::Object(details),
            ));
        };
        if model != default_model {
            return Err(GatewayTargetError::new(
                "model_unavailable",
                format!(
                    "The {provider} model catalog is unavailable. Only its configured default \"{default_model}\" can be used safely; custom model \"{model}\" was not verified."
                ),
                json!({ "provider": provider, "requestedModel": model }),
            ));
        }
        validate_options_without_catalog(target)?;
        return Ok(normalized_target);
    }
    let descriptor = descriptor.expect("descriptor exists when catalog models are present");
    validate_advertised_option(target, descriptor)?;
    if provider == "claudeAgent" {
        let slug = descriptor.get("slug").and_then(Value::as_str).unwrap_or("");
        let resolved_model = descriptor
            .get("resolvedModel")
            .and_then(Value::as_str)
            .filter(|resolved| !resolved.is_empty());
        let has_explicit_context_option = target
            .get("options")
            .and_then(Value::as_object)
            .is_some_and(|options| {
                options.contains_key("autoCompactWindow") || options.contains_key("contextWindow")
            });
        if (slug != "default" || has_explicit_context_option)
            && let Some(resolved_model) = resolved_model
            && strip_claude_context_window_suffix(resolved_model) != model
        {
            let suffix = if get_claude_context_window_suffix(&model).as_deref() == Some("1m")
                && get_claude_context_window_suffix(resolved_model).is_none()
            {
                "[1m]"
            } else {
                ""
            };
            let mut resolved_target = normalized_target;
            if let Some(object) = resolved_target.as_object_mut() {
                object.insert("model".into(), json!(format!("{resolved_model}{suffix}")));
            }
            return Ok(resolved_target);
        }
    }
    Ok(normalized_target)
}

pub(crate) fn resolve_automation_target_with(
    target: &Value,
    settings: &Value,
    statuses: &[Value],
    workspace_root: Option<&str>,
    discovery: &DiscoveryFn<'_>,
) -> Result<Value, GatewayTargetError> {
    let provider = target_provider(target);
    let availabilities = load_provider_availabilities(settings, statuses);
    let availability = availabilities.get(provider);
    resolve_agent_gateway_target(target, availability, workspace_root, discovery)
}

pub(crate) fn resolve_automation_target(
    target: &Value,
    workspace_root: &str,
) -> Result<Value, GatewayTargetError> {
    #[cfg(test)]
    if let Some(result) = test_target_result(target, workspace_root) {
        return result;
    }
    let settings = crate::server_settings::current();
    let statuses = crate::provider_cache::provider_statuses();
    resolve_automation_target_with(
        target,
        &settings,
        &statuses,
        Some(workspace_root),
        &discover_models,
    )
}

fn discover_models(provider: &str, instance_id: Option<&str>, cwd: Option<&str>) -> Result<Value,String> {
        let mut payload = Map::new();
        payload.insert("provider".into(), json!(provider));
        if let Some(instance_id) = instance_id {
            payload.insert("instanceId".into(), json!(instance_id));
        }
        if let Some(cwd) = cwd {
            payload.insert("cwd".into(), json!(cwd));
        }
        crate::provider_cache::handle("provider.listModels", &Value::Object(payload))
            .map_err(|error| error.0)
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct TestTargetHarness {
    pub settings: Value,
    pub statuses: Vec<Value>,
    pub models: HashMap<String, Result<Value, String>>,
}

#[cfg(test)]
thread_local! {
    static TEST_TARGET_HARNESS: std::cell::RefCell<Option<TestTargetHarness>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_target_harness(harness: TestTargetHarness) {
    TEST_TARGET_HARNESS.with(|slot| {
        *slot.borrow_mut() = Some(harness);
    });
}

#[cfg(test)]
pub(crate) fn clear_test_target_harness() {
    TEST_TARGET_HARNESS.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

#[cfg(test)]
fn test_target_result(
    target: &Value,
    workspace_root: &str,
) -> Option<Result<Value, GatewayTargetError>> {
    TEST_TARGET_HARNESS.with(|slot| {
        let slot = slot.borrow();
        let harness = slot.as_ref()?;
        let discovery = |provider: &str, instance_id: Option<&str>, _cwd: Option<&str>| {
            let instance_key = format!("{provider}\0{}", instance_id.unwrap_or(""));
            if let Some(found) = harness.models.get(&instance_key) {
                return found.clone();
            }
            if let Some(found) = harness.models.get(provider) {
                return found.clone();
            }
            Ok(json!({ "models": [] }))
        };
        Some(resolve_automation_target_with(
            target,
            &harness.settings,
            &harness.statuses,
            Some(workspace_root),
            &discovery,
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovery_for(
        models: Value,
    ) -> impl Fn(&str, Option<&str>, Option<&str>) -> Result<Value, String> {
        move |_provider, _instance, _cwd| Ok(models.clone())
    }

    fn target(provider: &str, model: &str) -> Value {
        json!({ "provider": provider, "model": model })
    }

    #[test]
    fn disabled_provider_fails_before_discovery() {
        let calls = std::cell::Cell::new(0);
        let discovery = |_provider: &str, _instance: Option<&str>, _cwd: Option<&str>| {
            calls.set(calls.get() + 1);
            Ok(json!({ "models": [], "source": "test" }))
        };
        let availability = ProviderAvailability {
            enabled: false,
            available: None,
            auth_status: None,
            message: None,
            instances: None,
        };
        let error = resolve_agent_gateway_target(
            &target("codex", "gpt-5.5"),
            Some(&availability),
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(error.code, "provider_unavailable");
        assert_eq!(
            error.message,
            "Provider \"codex\" is disabled in Synara settings."
        );
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn unavailable_authenticated_provider_reports_structured_details() {
        let discovery = discovery_for(json!({ "models": [] }));
        let availability = ProviderAvailability {
            enabled: true,
            available: Some(false),
            auth_status: Some("unauthenticated".to_string()),
            message: Some("Claude is not authenticated.".to_string()),
            instances: None,
        };
        let error = resolve_agent_gateway_target(
            &target("claudeAgent", "claude-sonnet-5"),
            Some(&availability),
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(error.code, "provider_unavailable");
        assert_eq!(error.message, "Claude is not authenticated.");
        assert_eq!(
            error.details,
            json!({ "provider": "claudeAgent", "enabled": true, "authStatus": "unauthenticated" })
        );
    }

    #[test]
    fn explicit_instances_validate_before_discovery_and_pass_instance_to_discovery() {
        let instances = vec![
            ProviderInstanceAvailability {
                instance_id: "codex".to_string(),
                display_name: "Codex".to_string(),
                is_default: true,
                enabled: true,
                available: Some(true),
                auth_status: Some("authenticated".to_string()),
            },
            ProviderInstanceAvailability {
                instance_id: "codex_disabled".to_string(),
                display_name: "Disabled Codex".to_string(),
                is_default: false,
                enabled: false,
                available: None,
                auth_status: None,
            },
        ];
        let availability = ProviderAvailability {
            enabled: true,
            available: None,
            auth_status: None,
            message: None,
            instances: Some(instances),
        };
        let missing = resolve_agent_gateway_target(
            &json!({ "provider": "codex", "instanceId": "claude_work", "model": "gpt-5.5" }),
            Some(&availability),
            None,
            &discovery_for(json!({ "models": [] })),
        )
        .unwrap_err();
        assert_eq!(missing.code, "provider_unavailable");
        assert!(missing.message.contains("not configured"));
        assert_eq!(
            missing.details["availableInstanceIds"],
            json!(["codex", "codex_disabled"])
        );

        let disabled = resolve_agent_gateway_target(
            &json!({ "provider": "codex", "instanceId": "codex_disabled", "model": "gpt-5.5" }),
            Some(&availability),
            None,
            &discovery_for(json!({ "models": [] })),
        )
        .unwrap_err();
        assert_eq!(disabled.code, "provider_unavailable");
        assert_eq!(
            disabled.message,
            "Provider instance \"codex_disabled\" is disabled in Synara settings."
        );
        assert_eq!(
            disabled.details,
            json!({ "provider": "codex", "instanceId": "codex_disabled" })
        );

        let observed = std::cell::RefCell::new(None::<(String, Option<String>)>);
        let discovery = |provider: &str, instance_id: Option<&str>, _cwd: Option<&str>| {
            *observed.borrow_mut() = Some((provider.to_string(), instance_id.map(str::to_string)));
            Ok(json!({ "models": [{ "slug": "gpt-5.5-work", "name": "Work" }], "source": "test" }))
        };
        let work = json!({ "provider": "codex", "instanceId": "codex", "model": "gpt-5.5-work" });
        let resolved = resolve_agent_gateway_target(
            &json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-5.5-work"
            }),
            Some(&availability),
            Some("C:\\work"),
            &discovery,
        )
        .expect("instance target resolves");
        assert_eq!(
            resolved,
            json!({
                "provider": "codex",
                "instanceId": "codex",
                "model": "gpt-5.5-work"
            })
        );
        assert_eq!(
            *observed.borrow(),
            Some(("codex".to_string(), Some("codex".to_string())))
        );
        let _ = work;
    }

    #[test]
    fn guessed_model_and_invalid_options_are_structured_target_errors() {
        let models = json!({ "models": [{
            "slug": "gpt-5.6-terra",
            "name": "GPT-5.6 Terra",
            "supportedReasoningEfforts": [
                { "value": "low", "label": "Low" },
                { "value": "high", "label": "High" }
            ],
            "optionDescriptors": [{
                "id": "variant",
                "label": "Variant",
                "type": "select",
                "options": [{ "id": "high", "label": "High" }]
            }]
        }] });
        let discovery = discovery_for(models);
        let missing_model = resolve_agent_gateway_target(
            &target("codex", "gpt-5.6-terra-low"),
            None,
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(missing_model.code, "model_unavailable");
        assert_eq!(
            missing_model.message,
            "Model \"gpt-5.6-terra-low\" is not available for codex. Use an exact slug from synara_capabilities."
        );
        assert_eq!(
            missing_model.details,
            json!({
                "provider": "codex",
                "requestedModel": "gpt-5.6-terra-low",
                "availableModels": ["gpt-5.6-terra"]
            })
        );

        let option = resolve_agent_gateway_target(
            &json!({
                "provider": "codex",
                "model": "gpt-5.6-terra",
                "options": { "reasoningEffort": "invented" }
            }),
            None,
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(option.code, "model_option_unavailable");
        assert_eq!(
            option.message,
            "Option \"invented\" is not available for codex/gpt-5.6-terra. Available values: low, high."
        );
        assert_eq!(
            option.details,
            json!({
                "provider": "codex",
                "model": "gpt-5.6-terra",
                "option": "invented",
                "available": ["low", "high"]
            })
        );

        let unknown = resolve_agent_gateway_target(
            &json!({
                "provider": "codex",
                "model": "gpt-5.6-terra",
                "options": { "inventedOption": "invented-value" }
            }),
            None,
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(unknown.code, "model_option_unavailable");
    }

    #[test]
    fn discovery_failure_allows_only_configured_default_and_validates_options() {
        let discovery = |_provider: &str, _instance: Option<&str>, _cwd: Option<&str>| {
            Err("temporary discovery failure".to_string())
        };
        let availability = ProviderAvailability {
            enabled: true,
            available: Some(true),
            auth_status: Some("authenticated".to_string()),
            message: None,
            instances: None,
        };
        let default = target("codex", "gpt-6-astra");
        let resolved =
            resolve_agent_gateway_target(&default, Some(&availability), None, &discovery)
                .expect("configured default survives failed discovery");
        assert_eq!(resolved, default);

        let custom = resolve_agent_gateway_target(
            &target("codex", "gpt-5.6-terra"),
            Some(&availability),
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(custom.code, "model_unavailable");
        assert_eq!(
            custom.message,
            "The codex model catalog is unavailable. Only its configured default \"gpt-6-astra\" can be used safely; custom model \"gpt-5.6-terra\" was not verified."
        );

        let option = resolve_agent_gateway_target(
            &json!({
                "provider": "codex",
                "model": "gpt-6-astra",
                "options": { "reasoningEffort": "invented" }
            }),
            Some(&availability),
            None,
            &discovery,
        )
        .unwrap_err();
        assert_eq!(option.code, "model_option_unavailable");
    }

    #[test]
    fn provider_option_validation_covers_registry_and_discovered_descriptors() {
        let descriptor = json!({
            "slug": "cursor-model",
            "name": "Cursor model",
            "supportedReasoningEfforts": [{ "value": "low", "label": "Low" }],
            "supportsFastMode": true,
            "supportsThinkingToggle": true,
            "contextWindowOptions": [{ "value": "wide", "label": "Wide" }]
        });
        let discovery = discovery_for(json!({ "models": [descriptor] }));
        let accepted = json!({
            "provider": "cursor",
            "model": "cursor-model",
            "options": {
                "reasoningEffort": "low",
                "fastMode": true,
                "thinking": true,
                "contextWindow": "wide"
            }
        });
        assert_eq!(
            resolve_agent_gateway_target(&accepted, None, None, &discovery).unwrap(),
            accepted
        );
        for options in [
            json!({ "fastMode": true }),
            json!({ "thinking": true }),
            json!({ "contextWindow": "wide" }),
        ] {
            let restricted = json!({
                "slug": "cursor-model",
                "name": "Cursor model",
                "supportedReasoningEfforts": [{ "value": "low", "label": "Low" }],
                "supportsFastMode": false,
                "supportsThinkingToggle": false,
                "contextWindowOptions": []
            });
            let restricted_discovery = discovery_for(json!({ "models": [restricted] }));
            let error = resolve_agent_gateway_target(
                &json!({ "provider": "cursor", "model": "cursor-model", "options": options }),
                None,
                None,
                &restricted_discovery,
            )
            .unwrap_err();
            assert_eq!(error.code, "model_option_unavailable");
        }

        let bare = json!({ "models": [{ "slug": "omp-bare", "name": "omp-bare" }] });
        let bare_discovery = discovery_for(bare);
        let accepted_omp = json!({
            "provider": "omp",
            "model": "omp-bare",
            "options": { "thinkingLevel": "max" }
        });
        assert_eq!(
            resolve_agent_gateway_target(&accepted_omp, None, None, &bare_discovery).unwrap(),
            accepted_omp
        );
        assert_eq!(
            resolve_agent_gateway_target(
                &json!({
                    "provider": "omp",
                    "model": "omp-bare",
                    "options": { "thinkingLevel": "invented" }
                }),
                None,
                None,
                &bare_discovery,
            )
            .unwrap_err()
            .code,
            "model_option_unavailable"
        );

        let opencode = json!({ "models": [{
            "slug": "opencode-model",
            "name": "OpenCode model",
            "optionDescriptors": [{
                "id": "variant",
                "label": "Variant",
                "type": "select",
                "options": [{ "id": "high", "label": "High" }]
            }]
        }] });
        let opencode_discovery = discovery_for(opencode);
        let custom_agent = json!({
            "provider": "opencode",
            "model": "opencode-model",
            "options": { "agent": "custom-agent" }
        });
        assert_eq!(
            resolve_agent_gateway_target(&custom_agent, None, None, &opencode_discovery).unwrap(),
            custom_agent
        );
        assert_eq!(
            resolve_agent_gateway_target(
                &json!({
                    "provider": "opencode",
                    "model": "opencode-model",
                    "options": { "variant": "invented" }
                }),
                None,
                None,
                &opencode_discovery,
            )
            .unwrap_err()
            .code,
            "model_option_unavailable"
        );
    }

    #[test]
    fn claude_alias_resolution_and_canonicalization_match_upstream() {
        let claude_discovery = discovery_for(json!({ "models": [
            { "slug": "default", "name": "Default", "resolvedModel": "claude-opus-6[1m]" },
            {
                "slug": "fable",
                "name": "Fable 5.2",
                "resolvedModel": "claude-fable-5-2",
                "supportsAutoMode": true,
                "supportedReasoningEfforts": [{ "value": "high", "label": "High" }]
            },
            { "slug": "opus[1m]", "name": "Opus", "resolvedModel": "claude-opus-6" },
            { "slug": "claude-fable-5-1", "name": "Fable 5.1", "resolvedModel": "claude-fable-5-1" },
            { "slug": "team-sonnet", "name": "Team Sonnet" }
        ] }));
        let resolved = resolve_agent_gateway_target(
            &json!({ "provider": "claudeAgent", "model": "fable", "options": { "effort": "high" } }),
            None,
            None,
            &claude_discovery,
        )
        .unwrap();
        assert_eq!(
            resolved,
            json!({
                "provider": "claudeAgent",
                "model": "claude-fable-5-2",
                "options": { "effort": "high" },
                "supportsAutoMode": true
            })
        );
        let resolve_model = |model: &str| {
            resolve_agent_gateway_target(
                &json!({ "provider": "claudeAgent", "model": model }),
                None,
                None,
                &claude_discovery,
            )
            .map(|value| value["model"].as_str().unwrap_or("").to_string())
        };
        assert_eq!(resolve_model("opus[1m]").unwrap(), "claude-opus-6[1m]");
        assert_eq!(
            resolve_model("claude-fable-5-2").unwrap(),
            "claude-fable-5-2"
        );
        assert_eq!(
            resolve_model("claude-fable-5-1").unwrap(),
            "claude-fable-5-1"
        );
        assert_eq!(resolve_model("team-sonnet").unwrap(), "team-sonnet");
        assert_eq!(resolve_model("default").unwrap(), "default");

        let ambiguous_discovery = discovery_for(json!({ "models": [
            { "slug": "opus", "name": "Opus", "resolvedModel": "claude-opus-6[1m]" },
            { "slug": "team-opus", "name": "Team Opus", "resolvedModel": "claude-opus-6[1m]" }
        ] }));
        let ambiguous = resolve_agent_gateway_target(
            &json!({ "provider": "claudeAgent", "model": "claude-opus-6" }),
            None,
            None,
            &ambiguous_discovery,
        )
        .unwrap_err();
        assert_eq!(ambiguous.code, "model_unavailable");
    }

    #[test]
    fn claude_auto_mode_claim_comes_from_discovery_and_alias_window_is_kept() {
        for supported in [Some(true), Some(false), None] {
            let mut model = json!({
                "slug": "sonnet",
                "name": "Sonnet",
                "resolvedModel": "claude-sonnet-5",
                "optionDescriptors": [{
                    "id": "autoCompactWindow",
                    "label": "Context",
                    "type": "select",
                    "options": [{ "id": "200k", "label": "200k" }]
                }]
            });
            if let Some(flag) = supported {
                model["supportsAutoMode"] = json!(flag);
            }
            let discovery = discovery_for(json!({ "models": [model] }));
            let resolved = resolve_agent_gateway_target(
                &json!({
                    "provider": "claudeAgent",
                    "model": "sonnet",
                    "supportsAutoMode": !supported.unwrap_or(true),
                    "options": { "autoCompactWindow": "200k" }
                }),
                None,
                None,
                &discovery,
            )
            .unwrap();
            let mut expected = Map::new();
            expected.insert("provider".into(), json!("claudeAgent"));
            expected.insert("model".into(), json!("claude-sonnet-5"));
            expected.insert("options".into(), json!({ "autoCompactWindow": "200k" }));
            if let Some(flag) = supported {
                expected.insert("supportsAutoMode".into(), json!(flag));
            }
            assert_eq!(resolved, Value::Object(expected));
        }
    }

    #[test]
    fn claude_context_window_option_falls_back_to_discovered_auto_compact_descriptor() {
        let descriptor = json!({
            "slug": "sonnet",
            "name": "Sonnet",
            "resolvedModel": "claude-sonnet-5",
            "optionDescriptors": [{
                "id": "autoCompactWindow",
                "label": "Context",
                "type": "select",
                "options": [{ "id": "200k", "label": "200k" }]
            }]
        });
        let discovery = discovery_for(json!({ "models": [descriptor] }));
        let accepted = json!({
            "provider": "claudeAgent",
            "model": "sonnet",
            "options": { "contextWindow": "200k" }
        });
        assert_eq!(
            resolve_agent_gateway_target(&accepted, None, None, &discovery).unwrap(),
            json!({
                "provider": "claudeAgent",
                "model": "claude-sonnet-5",
                "options": { "contextWindow": "200k" }
            })
        );
    }

    #[test]
    fn availability_projection_uses_settings_and_provider_statuses() {
        let settings = json!({
            "providers": { "codex": { "enabled": true } },
            "providerInstances": { "codex_work": { "driver": "codex", "enabled": true } }
        });
        let statuses = vec![json!({
            "provider": "codex",
            "driver": "codex",
            "instanceId": "codex",
            "available": true,
            "authStatus": "authenticated"
        })];
        let availabilities = load_provider_availabilities(&settings, &statuses);
        let codex = availabilities.get("codex").expect("codex availability");
        assert!(codex.enabled);
        assert_eq!(codex.available, Some(true));
        assert_eq!(codex.auth_status.as_deref(), Some("authenticated"));
        let instances = codex.instances.as_ref().expect("instances");
        let default = instances
            .iter()
            .find(|instance| instance.instance_id == "codex")
            .unwrap();
        assert!(default.is_default);
        assert_eq!(default.available, Some(true));
        let work = instances
            .iter()
            .find(|instance| instance.instance_id == "codex_work")
            .unwrap();
        assert!(!work.is_default);
        assert_eq!(work.available, None);
        let claude = availabilities
            .get("claudeAgent")
            .expect("claude availability");
        assert!(claude.enabled);
        assert_eq!(claude.available, None);
    }
}
