//! Describe the same instances, targets and options that task creation validates.
use super::*;

pub(crate) fn providers(cwd: Option<&str>) -> Vec<Value> {
    let availability = load_provider_availabilities(
        &crate::server_settings::current(),
        &crate::provider_cache::provider_statuses(),
    );
    PROVIDER_KINDS.iter().map(|&provider| {
        let status = &availability[provider];
        let instances: Vec<_> = status.instances.iter().flatten().map(|instance| {
            let mut row = json!({"instanceId":instance.instance_id,"displayName":instance.display_name,
                "enabled":instance.enabled,"isDefault":instance.is_default});
            if let Some(value) = instance.available { row["available"] = json!(value); }
            if let Some(value) = &instance.auth_status { row["authStatus"] = json!(value); }
            row
        }).collect();
        let mut row = json!({"provider":provider,"enabled":status.enabled,"instances":instances});
        if let Some(path) = cwd {
            let catalog = load_provider_catalog(provider,Some(status),None,Some(path),&discover_models);
            let modes: Vec<_> = ["approval-required","full-access"].into_iter()
                .filter(|mode|crate::agent_gateway_synara::provider_supports_delegated_runtime_mode(provider,mode)).collect();
            row["defaultModel"] = json!(catalog.default_model);
            row["models"] = Value::Array(catalog.models);
            row["runtimeModes"] = json!(modes);
            row["compatibleRuntimeModes"] = json!(modes);
            row["available"] = json!(catalog.available);
            if let Some(error) = catalog.error { row["error"] = json!(error); }
        } else {
            if let Some(value) = status.available { row["available"] = json!(value); }
            if let Some(value) = &status.message { row["message"] = json!(value); }
        }
        if let Some(value) = &status.auth_status { row["authStatus"] = json!(value); }
        row
    }).collect()
}

fn rules(provider: &str, primary: &str, model: &Value) -> Vec<Value> {
    let keys = match provider {
        "devin" => vec!["reasoningEffort", primary],
        "opencode" => vec![primary, "agent"],
        "claudeAgent" if descriptor_option(model, "autoCompactWindow").is_some() => {
            vec![primary, "autoCompactWindow"]
        }
        _ => vec![primary],
    };
    keys.into_iter().filter_map(|key| {
        let spec = option_rule_spec(provider,key)?;
        let custom = matches!(spec.validation, OptionValidation::NonEmptyString);
        let mut values = json!(spec.allowed_values);
        let mut discovered = spec.allowed_values.is_empty();
        if key == primary && !custom {
            if let Some(efforts) = model["supportedReasoningEfforts"].as_array().filter(|v|!v.is_empty()) {
                values = Value::Array(efforts.iter().map(|e|e["value"].clone()).collect());
                discovered = true;
            }
        }
        let descriptor = descriptor_option(model,key);
        let mut overridden = false;
        if let Some(option) = descriptor {
            match option["type"].as_str() {
                Some("select") => {
                    values = Value::Array(option["options"].as_array().into_iter().flatten().map(|v|v["id"].clone()).collect());
                    overridden = true;
                }
                Some("boolean") => {
                    values = json!([true,false]);
                    overridden = true;
                }
                _ => {}
            }
        }
        let source = if discovered || overridden {"model-discovery"} else {"provider-contract"};
        let mut rule = json!({"key":key,"valueType":"string","allowedValues":values,"allowedValuesSource":source});
        if custom { rule["allowsCustomValue"] = json!(!overridden); }
        Some(rule)
    }).collect()
}

fn example_options(primary: &str, rules: &[Value]) -> Value {
    let mut options = json!({});
    let usable = |rule: &&Value| {
        rule["allowedValues"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    };
    if let Some(rule) = rules
        .iter()
        .filter(usable)
        .find(|r| r["key"] == primary)
        .or_else(|| rules.iter().find(usable))
    {
        let key = rule["key"].as_str().unwrap_or(primary);
        let preferred: &[&str] = match key {
            "reasoningEffort" => &["medium", "low"],
            "thinkingLevel" => &["LOW", "low"],
            _ => &["low"],
        };
        let values = rule["allowedValues"].as_array().unwrap();
        options[key] = preferred
            .iter()
            .find_map(|&v| values.iter().find(|item| *item == v))
            .unwrap_or(&values[0])
            .clone();
    }
    options
}

pub(crate) fn target_construction(catalog: &Value) -> Value {
    let provider = catalog["provider"].as_str().unwrap_or_default();
    let primary = match provider {
        "pi" | "omp" => "thinkingLevel",
        "claudeAgent" => "effort",
        "opencode" => "variant",
        "devin" => "modelVariant",
        _ => "reasoningEffort",
    };
    let defaults = rules(provider, primary, &Value::Null);
    let alternatives: Vec<_> = defaults
        .iter()
        .filter(|v| v["key"] != primary)
        .map(|v| &v["key"])
        .collect();
    let mut by_model = json!({});
    for model in catalog["models"].as_array().into_iter().flatten() {
        if let Some(slug) = model["slug"].as_str() {
            by_model[slug] = Value::Array(rules(provider, primary, model));
        }
    }
    let slug = catalog["models"][0]["slug"]
        .as_str()
        .or_else(|| catalog["defaultModel"].as_str());
    let example = slug.filter(|_|catalog["available"]==true).map(|model| {
        let rules = by_model[model].as_array().unwrap_or(&defaults);
        json!({"provider":provider,"instanceId":provider,"model":model,"options":example_options(primary,rules)})
    });
    json!({
        "modelValueSource":"providers[].models[].slug",
        "instanceIdValueSource":"providers[].instances[].instanceId",
        "instanceIdSelectionRule":"Use an enabled instanceId advertised for this provider; omit it to use the provider's default instance.",
        "primaryOptionKey":primary,"alternativeOptionKeys":alternatives,
        "optionSelectionRule":"Use optionsByModel[model] when present. Its keys and valueType are authoritative. Choose from allowedValues unless allowsCustomValue is true; otherwise use providerOptions.",
        "providerOptions":defaults,"optionsByModel":by_model,"exampleTarget":example
    })
}
