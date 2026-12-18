//! Bridge between the blocking WS-RPC backend client and the rune app state.
//! A background thread owns the socket lifecycle: connect, fetch the shell
//! snapshot, subscribe to shell events, refetch on each event, reconnect on
//! drop. Mutations reach the UI through `AppHandle::update`.

use crate::state::{self, ShellState};
use crate::ws_client::Client;
use rune::AppHandle;
use serde_json::json;
use std::sync::mpsc::channel;
use std::time::Duration;

/// Trim the front of `buf` so its byte length stays `<= max_bytes`, advancing
/// to the next valid UTF-8 char boundary so `drain(..cut)` can never panic on
/// multi-byte terminal output (box drawing, emoji, accented text).
pub(crate) fn trim_terminal_scrollback(buf: &mut String, max_bytes: usize) {
    if buf.len() <= max_bytes {
        return;
    }
    let mut cut = buf.len() - max_bytes;
    while cut < buf.len() && !buf.is_char_boundary(cut) {
        cut += 1;
    }
    buf.drain(..cut);
}

pub(crate) fn disabled_providers_from_settings(settings: &serde_json::Value) -> Vec<String> {
    // Server settings also contain non-user-selectable templates such as `acp`
    // (disabled by default). Upstream derives disabledProviders only over the
    // user-facing provider kinds.
    let mut disabled = settings
        .get("providers")
        .and_then(serde_json::Value::as_object)
        .map(|providers| {
            providers
                .iter()
                .filter(|(provider, config)| {
                    crate::USER_PROVIDER_KINDS.contains(&provider.as_str())
                        && config.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
                })
                .map(|(provider, _)| provider.clone())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    disabled.sort();
    disabled
}

fn claude_binary_path_display(value: &str) -> String {
    // Upstream's local settings drop the default command name so it does not
    // look like a custom path; blank means "use claude from PATH".
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "claude" {
        String::new()
    } else {
        trimmed.to_string()
    }
}

fn sync_claude_text_setting(
    input: &mut rune::TextEdit,
    committed: &mut String,
    value: String,
) {
    *committed = value.clone();
    if !input.focused && input.text != value {
        *input = rune::TextEdit::new(value);
    }
}

pub(crate) fn apply_server_provider_settings(
    settings: &serde_json::Value,
    handle: &AppHandle<ShellState>,
) -> bool {
    let default_mode = if settings["defaultThreadEnvMode"] == "worktree" { "worktree" } else { "local" };
    let git_model = crate::general::git_model(&settings["textGenerationModelSelection"]);
    let attribution = settings["gitAttributionEnabled"].as_bool().unwrap_or(true);
    let style = crate::general::Menu::WritingStyle.read_key(settings["sourceControlWritingStyle"].as_str());
    let instructions = settings["sourceControlCustomInstructions"].as_str().unwrap_or_default().to_owned();
    let title_limit = &settings["threadTitleMaxWords"];
    let numeric_limit = title_limit.as_u64().map(|words| words.to_string());
    let title_words = crate::general::Menu::TitleWords.read_key(title_limit.as_str().or(numeric_limit.as_deref()));
    let sidechat_expiry = crate::general::SIDECHAT_EXPIRY.iter()
        .position(|&value| settings["sidechatExpiry"] == value)
        .unwrap_or_default();
    let disabled = disabled_providers_from_settings(settings);
    let disabled_skills = crate::settings::skills::disabled_names(settings);
    let account_options = crate::derive_provider_account_options(settings, &disabled);
    let runtime = crate::settings::account_editor::snapshot(settings, &account_options);
    let custom_models = custom_models_by_provider(settings);
    let codex_selected_account_id = crate::resolve_selected_codex_account_id(settings);
    let claude_confirm_cold_cache_resume = settings
        .pointer("/providers/claudeAgent/confirmColdCacheResume")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let claude_enable_artifacts = settings
        .pointer("/providers/claudeAgent/enableArtifacts")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let claude_binary_path = claude_binary_path_display(
        settings
            .pointer("/providers/claudeAgent/binaryPath")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(""),
    );
    let claude_home_path = settings
        .pointer("/providers/claudeAgent/homePath")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let pi_agent_dir = settings
        .pointer("/providers/pi/agentDir")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let omp_agent_dir = settings
        .pointer("/providers/omp/agentDir")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let changed = crate::load_disabled_providers() != disabled;
    crate::save_disabled_providers(&disabled);
    handle.update(move |s, _tx| {
        s.general.git_model = git_model;
        crate::settings::skills::sync_disabled(s, disabled_skills);
        s.settings_toggles.insert("models-attribution".into(), attribution);
        s.general.writing_style = style;
        if s.general.instructions_due.is_none() && !s.general.instructions.focused
            && s.general.instructions.text != instructions
        {
            s.general.instructions = rune::TextEdit::new(instructions);
        }
        s.general.default_mode = default_mode;
        s.general.sidechat_expiry = sidechat_expiry;
        s.general.title_words = title_words;
        s.disabled_providers = disabled;
        s.provider_account_options = account_options;
        s.account_editor.sync(runtime);
        s.custom_models_by_provider = custom_models;
        s.codex_selected_account_id = codex_selected_account_id;
        s.claude_confirm_cold_cache_resume = claude_confirm_cold_cache_resume;
        s.claude_enable_artifacts = claude_enable_artifacts;
        s.pi_agent_dir = pi_agent_dir;
        s.omp_agent_dir = omp_agent_dir;
        sync_claude_text_setting(
            &mut s.claude_binary_path_input,
            &mut s.claude_binary_path_committed,
            claude_binary_path,
        );
        sync_claude_text_setting(
            &mut s.claude_home_path_input,
            &mut s.claude_home_path_committed,
            claude_home_path,
        );
        if s.selected_thread.is_none() && !crate::apply_sticky_model_selection(s) {
            crate::apply_default_or_available_model_selection(s);
        }
    });
    changed
}

pub(crate) fn sync_server_provider_settings(client: &Client, handle: &AppHandle<ShellState>) {
    if let Ok(Some(settings)) = client.call_result("server.getSettings", json!({})) {
        apply_server_provider_settings(&settings, handle);
    }
}

pub(crate) type ModelCatalogTarget = (String, String);

/// One upstream model query per enabled provider instance. Server settings are
/// authoritative; when they are unavailable the implicit default instances are
/// used so a settings-RPC outage does not silence model discovery.
pub(crate) fn model_catalog_targets(
    settings: Option<&serde_json::Value>,
    disabled: &[String],
) -> Vec<ModelCatalogTarget> {
    let mut targets = Vec::new();
    if let Some(settings) = settings {
        for account in crate::derive_provider_account_options(settings, disabled) {
            if !account.enabled
                || targets
                    .iter()
                    .any(|target: &ModelCatalogTarget| target.0 == account.instance_id)
            {
                continue;
            }
            targets.push((account.instance_id, account.provider));
        }
    } else {
        for provider in crate::USER_PROVIDER_KINDS {
            if !disabled.iter().any(|entry| entry == provider) {
                targets.push((provider.to_string(), provider.to_string()));
            }
        }
    }
    targets
}

pub(crate) const MAX_CUSTOM_MODEL_COUNT: usize = 32;
pub(crate) const MAX_CUSTOM_MODEL_LENGTH: usize = 256;

fn normalized_custom_models(values: &serde_json::Value, provider: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(rows) = values.as_array() else {
        return out;
    };
    for row in rows {
        let Some(raw) = row.as_str() else {
            continue;
        };
        let slug = crate::model_metadata::normalize_model_slug(raw, provider);
        if slug.is_empty()
            || crate::model_metadata::model_slug_length(&slug) > MAX_CUSTOM_MODEL_LENGTH
            || crate::model_metadata::is_built_in_model_slug(provider, &slug)
            || out.iter().any(|existing| existing == &slug)
        {
            continue;
        }
        out.push(slug);
        if out.len() >= MAX_CUSTOM_MODEL_COUNT {
            break;
        }
    }
    out
}

fn is_derived_codex_account(settings: &serde_json::Value, instance_id: &str) -> bool {
    settings
        .get("providers")
        .and_then(|providers| providers.get("codex"))
        .and_then(|codex| codex.get("accounts"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|accounts| {
            accounts.iter().any(|account| {
                account
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| crate::codex_account_instance_id(id) == instance_id)
            })
        })
}

/// Provider-level custom model lists used by the Settings editor. Droid stays
/// editable nowhere upstream, but its persisted list still participates in the
/// catalog through `custom_models_for_account`.
pub(crate) fn custom_models_by_provider(
    settings: &serde_json::Value,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out = std::collections::BTreeMap::new();
    for provider in crate::USER_PROVIDER_KINDS {
        let models = settings
            .get("providers")
            .and_then(|providers| providers.get(provider))
            .and_then(|provider_settings| provider_settings.get("customModels"))
            .map(|models| normalized_custom_models(models, provider))
            .unwrap_or_default();
        out.insert(provider.to_string(), models);
    }
    out
}

/// Upstream `getCustomModelsForProviderInstance`: an explicit instance array
/// wins even when empty; default instances and derived legacy Codex accounts
/// inherit the provider list, while other non-default instances start empty.
pub(crate) fn custom_models_for_account(
    settings: &serde_json::Value,
    account: &crate::state::ProviderAccountOption,
) -> Vec<String> {
    if let Some(instance_models) = settings
        .get("providerInstances")
        .and_then(|instances| instances.get(&account.instance_id))
        .and_then(|instance| instance.get("config"))
        .and_then(|config| config.get("customModels"))
        .filter(|models| models.is_array())
    {
        return normalized_custom_models(instance_models, &account.provider);
    }
    if account.is_default
        || (account.provider == "codex"
            && is_derived_codex_account(settings, &account.instance_id))
    {
        return settings
            .get("providers")
            .and_then(|providers| providers.get(&account.provider))
            .and_then(|provider| provider.get("customModels"))
            .map(|models| normalized_custom_models(models, &account.provider))
            .unwrap_or_default();
    }
    Vec::new()
}

fn normalize_custom_slug_for_dynamic_merge(provider: &str, slug: &str) -> String {
    if provider == "grok" {
        return slug.trim().to_string();
    }
    if provider == "cursor" {
        return crate::model_metadata::normalize_cursor_model_variant_base_id(slug)
            .unwrap_or_else(|| slug.trim().to_string());
    }
    if provider == "claudeAgent" {
        return crate::model_metadata::normalize_model_slug(
            strip_trailing_bracket_suffix(slug),
            provider,
        );
    }
    crate::model_metadata::normalize_model_slug(slug, provider)
}

/// Merge custom slugs into the flattened catalog without losing which account
/// exposes them. A duplicate row is not needed for availability: one shared
/// model option can be exposed by different instances through `instances`.
pub(crate) fn append_custom_model_options(
    options: &mut Vec<crate::state::ModelOption>,
    instances: &mut std::collections::BTreeMap<(String, String), Vec<String>>,
    instance_order: &mut std::collections::BTreeMap<(String, String, String), usize>,
    scoped_dynamic_id_counts: &std::collections::BTreeMap<
        (String, String),
        std::collections::BTreeMap<String, usize>,
    >,
    dynamic_slugs_by_instance: &std::collections::BTreeMap<(String, String), Vec<String>>,
    custom_rows: Vec<(String, String, Vec<String>)>,
) {
    for (instance_id, provider, models) in custom_rows {
        let scoped_counts = matches!(provider.as_str(), "omp" | "pi" | "opencode")
            .then(|| scoped_dynamic_id_counts.get(&(instance_id.clone(), provider.clone())))
            .flatten();
        let mut next_index = instance_order
            .iter()
            .filter(|((row_instance, row_provider, _), _)| {
                row_instance == &instance_id && row_provider == &provider
            })
            .map(|(_, index)| *index + 1)
            .max()
            .unwrap_or(0);
        let dynamic_slugs = dynamic_slugs_by_instance.get(&(instance_id.clone(), provider.clone()));
        for slug in models {
            let normalized_custom_slug = normalize_custom_slug_for_dynamic_merge(&provider, &slug);
            if dynamic_slugs.is_some_and(|slugs| {
                slugs
                    .iter()
                    .any(|dynamic_slug| dynamic_slug == &normalized_custom_slug)
            }) {
                let key = (provider.clone(), normalized_custom_slug.clone());
                let instance_list = instances.entry(key).or_default();
                if !instance_list.contains(&instance_id) {
                    instance_list.push(instance_id.clone());
                }
                continue;
            }
            if scoped_counts.is_some_and(|counts| {
                !normalized_custom_slug.contains('/')
                    && counts.get(&normalized_custom_slug).copied() == Some(1)
            }) {
                continue;
            }
            let key = (provider.clone(), slug.clone());
            let instance_list = instances.entry(key.clone()).or_default();
            if !instance_list.contains(&instance_id) {
                instance_list.push(instance_id.clone());
            }
            let order_key = (instance_id.clone(), provider.clone(), slug.clone());
            if !instance_order.contains_key(&order_key) {
                instance_order.insert(order_key, next_index);
                next_index += 1;
            }
            if !options
                .iter()
                .any(|model| model.provider == key.0 && model.slug == key.1)
            {
                options.push(crate::state::ModelOption {
                    provider: provider.clone(),
                    name: slug.clone(),
                    slug,
                });
            }
        }
    }
}


fn strip_trailing_bracket_suffix(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.ends_with(']') {
        if let Some(open) = trimmed.rfind('[') {
            return trimmed[..open].trim_end();
        }
    }
    trimmed
}

/// Canonicalize a discovered slug enough to compare it with the static catalog.
/// Claude discovery reports aliases plus `resolvedModel`; upstream prefers the
/// concrete resolved id when it names a catalog/current-family Claude model.
fn normalize_discovered_model_slug(provider: &str, slug: &str, resolved: Option<&str>) -> String {
    if provider == "grok" {
        return slug.trim().to_string();
    }
    if provider == "cursor" {
        return crate::model_metadata::normalize_cursor_model_variant_base_id(slug)
            .unwrap_or_else(|| slug.trim().to_string());
    }
    if provider != "claudeAgent" {
        return crate::model_metadata::normalize_model_slug(slug, provider);
    }
    let normalize_claude = |value: &str| {
        crate::model_metadata::normalize_model_slug(
            strip_trailing_bracket_suffix(value),
            provider,
        )
    };
    if let Some(resolved) = resolved.filter(|value| !value.trim().is_empty()) {
        let resolved = normalize_claude(resolved);
        if crate::model_metadata::is_built_in_model_slug("claudeAgent", &resolved)
            || crate::model_metadata::resolve_newest_known_claude_family_model(&resolved).is_some()
        {
            return resolved;
        }
    }
    normalize_claude(slug)
}

fn static_model_name(provider: &str, slug: &str) -> Option<&'static str> {
    crate::model_metadata::built_in_model_options(provider)
        .iter()
        .find(|(built_in, _)| *built_in == slug)
        .map(|(_, name)| *name)
}

fn cursor_default_effort_for_group(base_slug: &str, efforts: &[String]) -> Option<String> {
    if efforts.is_empty() {
        return None;
    }
    if base_slug.contains("gpt") || base_slug.contains("codex") {
        return efforts
            .iter()
            .find(|effort| effort.as_str() == "medium")
            .cloned()
            .or_else(|| efforts.first().cloned());
    }
    if efforts.iter().any(|effort| effort == "high") {
        return Some("high".to_string());
    }
    efforts.first().cloned()
}

fn cursor_model_is_one_million_variant(model: &serde_json::Value) -> bool {
    if model
        .get("defaultContextWindow")
        .and_then(serde_json::Value::as_str)
        == Some("1m")
    {
        return true;
    }
    if model
        .get("contextWindowOptions")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|options| {
            options.iter().any(|option| {
                option.get("value").and_then(serde_json::Value::as_str) == Some("1m")
                    && option.get("isDefault").and_then(serde_json::Value::as_bool) == Some(true)
            })
        })
    {
        return true;
    }
    static ONE_M: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    model
        .get("name")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|name| {
            ONE_M
                .get_or_init(|| regex::Regex::new(r"\b1M\b").unwrap())
                .is_match(name)
        })
}

fn cursor_fallback_context_window_options(
    base_slug: &str,
    variants: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    if !variants.iter().any(cursor_model_is_one_million_variant) {
        return Vec::new();
    }
    let context = if base_slug == "gpt-5.5" || base_slug == "gpt-5.4" {
        Some(("272k", "272K"))
    } else if matches!(
        base_slug,
        "claude-fable-5-1"
            | "claude-fable-5"
            | "claude-sonnet-5"
            | "claude-opus-4-8"
            | "claude-opus-4-7"
    ) {
        Some(("300k", "300K"))
    } else if base_slug == "claude-opus-4-6" || base_slug == "claude-sonnet-4-6" {
        Some(("200k", "200K"))
    } else {
        None
    };
    let Some((value, label)) = context else {
        return Vec::new();
    };
    vec![
        json!({"value": value, "label": label, "isDefault": true}),
        json!({"value": "1m", "label": "1M"}),
    ]
}

/// Rust port of upstream `collapseCursorModelVariants`: one picker row per base
/// model, with runtime capability metadata unioned from its transport variants.
pub(crate) fn collapse_cursor_model_variants(
    models: &[serde_json::Value],
) -> Vec<serde_json::Value> {
    let mut groups: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    let mut positions: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for model in models {
        let raw_slug = model
            .get("slug")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let base_slug = crate::model_metadata::normalize_cursor_model_variant_base_id(raw_slug)
            .unwrap_or_else(|| raw_slug.to_string());
        if let Some(index) = positions.get(&base_slug).copied() {
            groups[index].1.push(model.clone());
        } else {
            positions.insert(base_slug.clone(), groups.len());
            groups.push((base_slug, vec![model.clone()]));
        }
    }

    groups
        .into_iter()
        .map(|(base_slug, variants)| {
            let preferred_name = variants
                .iter()
                .find(|variant| {
                    variant.get("slug").and_then(serde_json::Value::as_str) == Some(base_slug.as_str())
                })
                .and_then(|variant| variant.get("name"))
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    variants
                        .iter()
                        .find(|variant| {
                            !variant
                                .get("slug")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .ends_with("-fast")
                        })
                        .and_then(|variant| variant.get("name"))
                        .and_then(serde_json::Value::as_str)
                })
                .or_else(|| {
                    variants
                        .first()
                        .and_then(|variant| variant.get("name"))
                        .and_then(serde_json::Value::as_str)
                })
                .unwrap_or(base_slug.as_str());

            let mut seen_efforts = std::collections::HashSet::new();
            let mut efforts: Vec<(String, String)> = Vec::new();
            for variant in &variants {
                if let Some(rows) = variant
                    .get("supportedReasoningEfforts")
                    .and_then(serde_json::Value::as_array)
                {
                    for row in rows {
                        let Some(value) = row.get("value").and_then(serde_json::Value::as_str)
                        else {
                            continue;
                        };
                        if value.is_empty() || !seen_efforts.insert(value.to_string()) {
                            continue;
                        }
                        let label = row
                            .get("label")
                            .and_then(serde_json::Value::as_str)
                            .filter(|label| !label.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                crate::model_metadata::cursor_reasoning_label(value)
                            });
                        efforts.push((value.to_string(), label));
                    }
                }
                if let Some(value) = variant
                    .get("slug")
                    .and_then(serde_json::Value::as_str)
                    .and_then(crate::model_metadata::parse_cursor_cli_reasoning_effort)
                {
                    if seen_efforts.insert(value.clone()) {
                        let label = crate::model_metadata::cursor_reasoning_label(&value);
                        efforts.push((value, label));
                    }
                }
            }

            let effort_values = efforts
                .iter()
                .map(|(value, _)| value.clone())
                .collect::<Vec<_>>();
            let default_effort = variants
                .iter()
                .find(|variant| {
                    let slug = variant
                        .get("slug")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    crate::model_metadata::normalize_cursor_model_variant_base_id(slug)
                        .is_some_and(|normalized| normalized == slug)
                })
                .and_then(|variant| variant.get("defaultReasoningEffort"))
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| cursor_default_effort_for_group(&base_slug, &effort_values));

            let mut context_window_options =
                cursor_fallback_context_window_options(&base_slug, &variants);
            let mut seen_contexts = context_window_options
                .iter()
                .filter_map(|option| {
                    option
                        .get("value")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .collect::<std::collections::HashSet<_>>();
            for variant in &variants {
                let Some(rows) = variant
                    .get("contextWindowOptions")
                    .and_then(serde_json::Value::as_array)
                else {
                    continue;
                };
                for row in rows {
                    let Some(value) = row.get("value").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    if value.is_empty() || !seen_contexts.insert(value.to_string()) {
                        continue;
                    }
                    context_window_options.push(row.clone());
                }
            }

            let mut out = serde_json::Map::new();
            out.insert("slug".to_string(), json!(base_slug));
            out.insert(
                "name".to_string(),
                json!(crate::model_metadata::remove_cursor_variant_name_suffix(
                    preferred_name
                )),
            );
            for key in ["upstreamProviderId", "upstreamProviderName"] {
                if let Some(value) = variants
                    .first()
                    .and_then(|variant| variant.get(key))
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    out.insert(key.to_string(), json!(value));
                }
            }
            if !efforts.is_empty() {
                let effort_rows = efforts
                    .iter()
                    .map(|(value, label)| {
                        let mut row = json!({"value": value, "label": label});
                        if default_effort.as_deref() == Some(value.as_str()) {
                            row["isDefault"] = json!(true);
                        }
                        row
                    })
                    .collect::<Vec<_>>();
                out.insert("supportedReasoningEfforts".to_string(), json!(effort_rows));
                if let Some(default_effort) = default_effort {
                    out.insert("defaultReasoningEffort".to_string(), json!(default_effort));
                }
            }
            if variants.iter().any(|variant| {
                variant
                    .get("supportsFastMode")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
            }) {
                out.insert("supportsFastMode".to_string(), json!(true));
            }
            if variants.iter().any(|variant| {
                variant
                    .get("supportsThinkingToggle")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
            }) {
                out.insert("supportsThinkingToggle".to_string(), json!(true));
            }
            if !context_window_options.is_empty() {
                let default_context = context_window_options
                    .iter()
                    .find(|option| {
                        option.get("isDefault").and_then(serde_json::Value::as_bool) == Some(true)
                    })
                    .or_else(|| context_window_options.first())
                    .and_then(|option| option.get("value"))
                    .and_then(serde_json::Value::as_str);
                out.insert(
                    "contextWindowOptions".to_string(),
                    json!(context_window_options),
                );
                if let Some(default_context) = default_context {
                    out.insert("defaultContextWindow".to_string(), json!(default_context));
                }
            }
            serde_json::Value::Object(out)
        })
        .collect()
}

pub(crate) struct MergedModelCatalog {
    pub(crate) options: Vec<crate::state::ModelOption>,
    pub(crate) instances: std::collections::BTreeMap<(String, String), Vec<String>>,
    pub(crate) failed_providers: Vec<String>,
    pub(crate) attempted: usize,
    pub(crate) failed_attempts: usize,
    pub(crate) instance_order: std::collections::BTreeMap<(String, String, String), usize>,
    pub(crate) scoped_dynamic_id_counts: std::collections::BTreeMap<
        (String, String),
        std::collections::BTreeMap<String, usize>,
    >,
    pub(crate) dynamic_slugs_by_instance: std::collections::BTreeMap<(String, String), Vec<String>>,
    pub(crate) runtime_descriptors:
        std::collections::BTreeMap<(String, String, String), serde_json::Value>,
    pub(crate) native_commands_by_instance: std::collections::BTreeMap<(String, String), Vec<String>>,
}

fn parse_native_command_names(result: &serde_json::Value) -> Vec<String> {
    let mut native_commands = Vec::new();
    if let Some(commands) = result.get("commands").and_then(serde_json::Value::as_array) {
        for command in commands {
            let name = command
                .as_str()
                .or_else(|| command.get("name").and_then(serde_json::Value::as_str))
                .unwrap_or("")
                .trim()
                .trim_start_matches('/');
            if !name.is_empty() && !native_commands.iter().any(|known| known == name) {
                native_commands.push(name.to_string());
            }
        }
    }
    native_commands
}

pub(crate) fn merge_model_catalog_results(
    results: Vec<(ModelCatalogTarget, Option<serde_json::Value>)>,
) -> MergedModelCatalog {
    let mut options = Vec::new();
    let mut option_keys = std::collections::HashSet::new();
    let mut instances: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    let mut instance_order: std::collections::BTreeMap<(String, String, String), usize> =
        std::collections::BTreeMap::new();
    let mut scoped_dynamic_id_counts: std::collections::BTreeMap<
        (String, String),
        std::collections::BTreeMap<String, usize>,
    > = std::collections::BTreeMap::new();
    let mut dynamic_slugs_by_instance: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    let mut runtime_descriptors: std::collections::BTreeMap<
        (String, String, String),
        serde_json::Value,
    > = std::collections::BTreeMap::new();
    let mut native_commands_by_instance: std::collections::BTreeMap<(String, String), Vec<String>> =
        std::collections::BTreeMap::new();
    let mut attempted_providers = std::collections::BTreeSet::new();
    let mut successful_providers = std::collections::BTreeSet::new();
    let attempted = results.len();
    let mut failed_attempts = 0usize;

    for ((instance_id, provider), result) in results {
        attempted_providers.insert(provider.clone());
        let result_present = result.is_some();
        let native_commands = result
            .as_ref()
            .map(parse_native_command_names)
            .unwrap_or_default();
        native_commands_by_instance.insert((instance_id.clone(), provider.clone()), native_commands);
        let rows = result
            .as_ref()
            .and_then(|result| {
                result
                    .get("models")
                    .or_else(|| result.get("values"))
                    .and_then(serde_json::Value::as_array)
            })
            .cloned()
            .unwrap_or_default();
        let has_error = result
            .as_ref()
            .and_then(|result| result.get("error"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|error| !error.trim().is_empty());
        if !result_present || (rows.is_empty() && has_error) {
            failed_attempts += 1;
        } else {
            successful_providers.insert(provider.clone());
        }

        let catalog_rows = if provider == "cursor" {
            collapse_cursor_model_variants(&rows)
        } else {
            rows.clone()
        };
        let mut instance_rows = Vec::new();
        let mut seen_slugs = std::collections::HashSet::new();
        for model in &catalog_rows {
            let raw_slug = model
                .get("slug")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let raw_name = model
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let slug = normalize_discovered_model_slug(
                &provider,
                raw_slug,
                model.get("resolvedModel").and_then(serde_json::Value::as_str),
            );
            if slug.is_empty() || !seen_slugs.insert(slug.clone()) {
                continue;
            }
            let name = static_model_name(&provider, &slug)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if raw_name.is_empty() || raw_name == raw_slug || raw_name == slug {
                        slug.clone()
                    } else {
                        raw_name.to_string()
                    }
                });
            runtime_descriptors.insert(
                (instance_id.clone(), provider.clone(), slug.clone()),
                model.clone(),
            );
            instance_rows.push(crate::state::ModelOption {
                provider: provider.clone(),
                slug,
                name,
            });
        }

        dynamic_slugs_by_instance.insert(
            (instance_id.clone(), provider.clone()),
            instance_rows
                .iter()
                .map(|model| model.slug.clone())
                .collect(),
        );
        if matches!(provider.as_str(), "omp" | "pi" | "opencode") {
            let mut counts = std::collections::BTreeMap::new();
            for row in &instance_rows {
                let id_part = row.slug.rsplit('/').next().unwrap_or(row.slug.as_str());
                *counts.entry(id_part.to_string()).or_insert(0usize) += 1;
            }
            scoped_dynamic_id_counts.insert((instance_id.clone(), provider.clone()), counts);
        }

        // Upstream starts from the static catalog. A successful authoritative
        // catalog replaces those rows (Codex owns even a successful empty list),
        // while failed or unavailable discovery keeps the built-ins selectable.
        // Claude is the exception: discovery fills into the curated static order.
        let codex_authoritative_empty =
            result_present && provider == "codex" && rows.is_empty() && !has_error;
        let include_static_built_ins = if rows.is_empty() {
            !codex_authoritative_empty
        } else {
            provider == "claudeAgent"
        };
        if include_static_built_ins {
            for (slug, name) in crate::model_metadata::built_in_model_options(&provider) {
                if seen_slugs.insert((*slug).to_string()) {
                    instance_rows.push(crate::state::ModelOption {
                        provider: provider.clone(),
                        slug: (*slug).to_string(),
                        name: (*name).to_string(),
                    });
                }
            }
        }
        if provider == "claudeAgent" && !rows.is_empty() {
            // Unit ranks are doubled so a newer family release can sit exactly
            // half a static-catalog position before its family's newest model,
            // as upstream's `claudeModelRank` does.
            let rank = |slug: &str| -> isize {
                let options = crate::model_metadata::built_in_model_options("claudeAgent");
                if let Some(index) = options
                    .iter()
                    .position(|(built_in, _)| *built_in == slug)
                {
                    return (index as isize) * 2;
                }
                if let Some(newest) =
                    crate::model_metadata::resolve_newest_known_claude_family_model(slug)
                {
                    if let Some(index) = options
                        .iter()
                        .position(|(built_in, _)| *built_in == newest)
                    {
                        return (index as isize) * 2 - 1;
                    }
                }
                -2
            };
            instance_rows.sort_by_key(|model| rank(&model.slug));
        }

        for (row_index, model) in instance_rows.into_iter().enumerate() {
            instance_order.insert(
                (instance_id.clone(), provider.clone(), model.slug.clone()),
                row_index,
            );
            let key = (provider.clone(), model.slug.clone());
            let instance_list = instances.entry(key.clone()).or_default();
            if !instance_list.contains(&instance_id) {
                instance_list.push(instance_id.clone());
            }
            if option_keys.insert(key) {
                options.push(model);
            }
        }
    }
    let failed_providers = attempted_providers
        .difference(&successful_providers)
        .cloned()
        .collect();
    MergedModelCatalog {
        options,
        instances,
        failed_providers,
        attempted,
        failed_attempts,
        instance_order,
        scoped_dynamic_id_counts,
        dynamic_slugs_by_instance,
        runtime_descriptors,
        native_commands_by_instance,
    }
}

fn parse_provider_agent_options(result: &serde_json::Value) -> Vec<state::ProviderAgentOption> {
    result
        .get("agents")
        .and_then(serde_json::Value::as_array)
        .map(|agents| {
            agents
                .iter()
                .filter_map(|agent| {
                    let name = agent.get("name").and_then(serde_json::Value::as_str)?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let display_name = agent
                        .get("displayName")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or(name)
                        .to_string();
                    let description = agent
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .unwrap_or("")
                        .to_string();
                    Some(state::ProviderAgentOption {
                        name: name.to_string(),
                        display_name,
                        description,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}



pub(crate) fn provider_discovery_cwd(s: &ShellState) -> Option<String> {
    let thread = s
        .selected_thread
        .as_deref()
        .and_then(|thread_id| s.threads.iter().find(|thread| thread.id == thread_id))?;
    let worktree = thread.worktree_path.trim();
    if !worktree.is_empty() {
        return Some(worktree.to_string());
    }
    s.projects
        .iter()
        .find(|project| project.id == thread.project_id)
        .map(|project| project.root.trim())
        .filter(|root| !root.is_empty())
        .map(str::to_string)
}

const PROVIDER_AGENT_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(15 * 60);

pub(crate) fn provider_agents_need_fetch(s: &ShellState, provider: &str, instance_id: &str) -> bool {
    if provider != "opencode" {
        return false;
    }
    let key = (
        provider.to_string(),
        instance_id.to_string(),
        provider_discovery_cwd(s).unwrap_or_default(),
    );
    if s.provider_agents_pending.contains(&key) {
        return false;
    }
    s.provider_agents_fetched_at
        .get(&key)
        .is_none_or(|fetched_at| fetched_at.elapsed() >= PROVIDER_AGENT_STALE_AFTER)
}

pub(crate) fn queue_provider_agents_fetch(s: &mut ShellState, provider: &str, instance_id: &str) {
    if !provider_agents_need_fetch(s, provider, instance_id) {
        return;
    }
    let cwd = provider_discovery_cwd(s);
    s.provider_agents_pending.insert((
        provider.to_string(),
        instance_id.to_string(),
        cwd.clone().unwrap_or_default(),
    ));
    crate::commands::send(crate::commands::ShellCommand::FetchProviderAgents(
        provider.to_string(),
        instance_id.to_string(),
        cwd,
    ));
}

/// Lazy composer Agent discovery. Upstream only queries agents for the selected
/// provider/instance, so this is intentionally not part of the broad catalog
/// prefetch fanout.
pub(crate) fn fetch_provider_agents(
    client: &Client,
    handle: &AppHandle<ShellState>,
    provider: &str,
    instance_id: &str,
    cwd: Option<&str>,
) {
    if provider != "opencode" {
        return;
    }
    let provider_key = provider.to_string();
    let instance_key = instance_id.to_string();
    let cwd_key = cwd.unwrap_or_default().to_string();
    let agents = client
        .call(
            "provider.listAgents",
            json!({"provider": provider, "instanceId": instance_id, "cwd": cwd}),
        )
        .map(|result| parse_provider_agent_options(&result));
    handle.update(move |s, _tx| {
        let key = (
            provider_key.clone(),
            instance_key.clone(),
            cwd_key.clone(),
        );
        s.provider_agents_pending.remove(&key);
        if let Some(agents) = agents.clone() {
            s.provider_agents.insert(key.clone(), agents);
            s.provider_agents_fetched_at
                .insert(key, std::time::Instant::now());
        }
    });
}

fn nonempty_trimmed(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(crate) fn parse_provider_skills(
    result: &serde_json::Value,
) -> Vec<state::ProviderSkillOption> {
    let mut skills = Vec::new();
    let Some(rows) = result.get("skills").and_then(serde_json::Value::as_array) else {
        return skills;
    };
    for skill in rows {
        let Some(name) = nonempty_trimmed(skill.get("name")) else {
            continue;
        };
        let Some(path) = nonempty_trimmed(skill.get("path")) else {
            continue;
        };
        let interface = skill.get("interface");
        skills.push(state::ProviderSkillOption {
            name,
            description: nonempty_trimmed(skill.get("description")),
            path,
            enabled: skill
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            scope: nonempty_trimmed(skill.get("scope")),
            display_name: interface.and_then(|value| nonempty_trimmed(value.get("displayName"))),
            short_description: interface
                .and_then(|value| nonempty_trimmed(value.get("shortDescription"))),
        });
    }
    skills
}

/// Upstream `resolveProviderDiscoveryCwd` for composer skill discovery: the
/// active thread's worktree, then the active thread's project root, then the
/// server workspace cwd. Other projects are never used as a guess.
pub(crate) fn provider_skill_discovery_cwd(s: &ShellState) -> Option<String> {
    if let Some(thread_id) = s.selected_thread.as_deref() {
        if let Some(thread) = s.threads.iter().find(|thread| thread.id == thread_id) {
            let worktree = thread.worktree_path.trim();
            if !worktree.is_empty() {
                return Some(worktree.to_string());
            }
            if let Some(project) = s.projects.iter().find(|project| project.id == thread.project_id) {
                let root = project.root.trim();
                if !root.is_empty() {
                    return Some(root.to_string());
                }
            }
        }
    }
    let server_cwd = s.server_cwd.trim();
    if !server_cwd.is_empty() {
        return Some(server_cwd.to_string());
    }
    None
}

/// Upstream passes settings-level `agentDir` only for Pi and OMP skill
/// discovery; other providers always send no agent directory.
pub(crate) fn provider_skill_agent_dir(s: &ShellState, provider: &str) -> Option<String> {
    let raw = match provider {
        "pi" => &s.pi_agent_dir,
        "omp" => &s.omp_agent_dir,
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Upstream `useComposerDiscovery` skill query gate: discovery runs only on a
/// `slash-command`/`skill` composer trigger (or eagerly for Pi/OMP), only while
/// the resolved provider supports the merged skill catalog, and only when a
/// discovery cwd is available.
pub(crate) fn provider_skills_discovery_enabled(
    s: &ShellState,
    provider: &str,
    instance_id: &str,
) -> bool {
    let provider_always_enabled = provider == "pi" || provider == "omp";
    if !provider_always_enabled
        && !crate::composer::composer_skill_discovery_triggered(&s.prompt.text)
    {
        return false;
    }
    if !provider_always_enabled {
        let globally_enabled = !s
            .disabled_providers
            .iter()
            .any(|disabled| disabled == provider);
        let instance_enabled = s
            .provider_account_options
            .iter()
            .find(|account| account.provider == provider && account.instance_id == instance_id)
            .map(|account| account.enabled)
            .unwrap_or(true);
        if !globally_enabled || !instance_enabled {
            return false;
        }
    }
    provider_skill_discovery_cwd(s).is_some()
}

const PROVIDER_SKILL_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn provider_skill_key(
    s: &ShellState,
    provider: &str,
    instance_id: &str,
) -> (String, String, String, String) {
    (
        instance_id.to_string(),
        provider.to_string(),
        provider_skill_discovery_cwd(s).unwrap_or_default(),
        provider_skill_agent_dir(s, provider).unwrap_or_default(),
    )
}

fn provider_skills_need_fetch_for_key(
    s: &ShellState,
    key: &(String, String, String, String),
) -> bool {
    if s.model_skills_pending.contains(key) {
        return false;
    }
    s.model_skills_fetched_at
        .get(key)
        .is_none_or(|fetched_at| fetched_at.elapsed() >= PROVIDER_SKILL_STALE_AFTER)
}

pub(crate) fn provider_skills_need_fetch(
    s: &ShellState,
    provider: &str,
    instance_id: &str,
) -> bool {
    let key = provider_skill_key(s, provider, instance_id);
    provider_skills_need_fetch_for_key(s, &key)
}

pub(crate) fn provider_skills_request_payload(
    provider: &str,
    instance_id: &str,
    cwd: &str,
    thread_id: Option<&str>,
    agent_dir: Option<&str>,
) -> serde_json::Value {
    let mut payload = json!({"provider": provider, "cwd": cwd});
    let instance_id = instance_id.trim();
    if !instance_id.is_empty() {
        payload["instanceId"] = json!(instance_id);
    }
    if let Some(thread_id) = thread_id.map(str::trim).filter(|value| !value.is_empty()) {
        payload["threadId"] = json!(thread_id);
    }
    if let Some(agent_dir) = agent_dir.map(str::trim).filter(|value| !value.is_empty()) {
        payload["agentDir"] = json!(agent_dir);
    }
    payload
}

pub(crate) fn queue_provider_skills_fetch(
    s: &mut ShellState,
    provider: &str,
    instance_id: &str,
) {
    if !provider_skills_discovery_enabled(s, provider, instance_id) {
        return;
    }
    let Some(cwd) = provider_skill_discovery_cwd(s) else {
        return;
    };
    let agent_dir = provider_skill_agent_dir(s, provider);
    let key = (
        instance_id.to_string(),
        provider.to_string(),
        cwd.clone(),
        agent_dir.clone().unwrap_or_default(),
    );
    if !provider_skills_need_fetch_for_key(s, &key) {
        return;
    }
    s.model_skills_pending.insert(key);
    crate::commands::send(crate::commands::ShellCommand::FetchProviderSkills(
        provider.to_string(),
        instance_id.to_string(),
        Some(cwd),
        s.selected_thread.clone(),
        agent_dir,
    ));
}

pub(crate) fn fetch_provider_skills(
    client: &Client,
    handle: &AppHandle<ShellState>,
    provider: &str,
    instance_id: &str,
    cwd: Option<&str>,
    thread_id: Option<&str>,
    agent_dir: Option<&str>,
) {
    let Some(cwd) = cwd.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    let agent_dir = agent_dir.map(str::trim).filter(|value| !value.is_empty());
    let payload = provider_skills_request_payload(provider, instance_id, cwd, thread_id, agent_dir);
    let skills = client
        .call("provider.listSkills", payload)
        .map(|result| parse_provider_skills(&result));
    let provider_key = provider.to_string();
    let instance_key = instance_id.to_string();
    let cwd_key = cwd.to_string();
    let agent_key = agent_dir.unwrap_or("").to_string();
    handle.update(move |s, _tx| {
        let key = (
            instance_key.clone(),
            provider_key.clone(),
            cwd_key.clone(),
            agent_key.clone(),
        );
        s.model_skills_pending.remove(&key);
        if let Some(skills) = skills.clone() {
            s.model_skills.insert(key.clone(), skills);
            s.model_skills_fetched_at
                .insert(key, std::time::Instant::now());
        }
    });
}

/// Refresh the picker model catalog. Disabled providers are not probed at all,
/// matching the upstream model catalog's disabled-provider guard. Queries are
/// per provider instance and run concurrently like the independent React Query
/// catalog entries upstream, while the merged state remains deterministic in
/// target order.
pub(crate) fn fetch_model_catalog(client: &Client, handle: &AppHandle<ShellState>) {
    // Settings events, provider toggles and startup can overlap. Serialize the
    // refresh instead of dropping one: the later caller rereads settings after
    // the earlier fetch, so account/custom-model edits are never lost.
    static FETCH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _fetch_guard = FETCH_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let local_disabled = crate::load_disabled_providers();
    let settings = client.call_result("server.getSettings", json!({})).ok().flatten();
    let disabled = settings
        .as_ref()
        .map(disabled_providers_from_settings)
        .unwrap_or(local_disabled);
    let targets = model_catalog_targets(settings.as_ref(), &disabled);
    let custom_rows = settings
        .as_ref()
        .map(|settings| {
            let accounts = crate::derive_provider_account_options(settings, &disabled);
            targets
                .iter()
                .filter_map(|(instance_id, provider)| {
                    let account = accounts.iter().find(|account| {
                        account.instance_id == *instance_id && account.provider == *provider
                    })?;
                    Some((
                        instance_id.clone(),
                        provider.clone(),
                        custom_models_for_account(settings, account),
                    ))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let results = std::thread::scope(|scope| {
        let handles = targets
            .iter()
            .map(|(instance_id, provider)| {
                let instance_id = instance_id.clone();
                let provider = provider.clone();
                scope.spawn(move || {
                    let result = client.call(
                        "provider.listModels",
                        json!({"provider": provider, "instanceId": instance_id, "cwd": null}),
                    );
                    ((instance_id, provider), result)
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .enumerate()
            .map(|(index, handle)| {
                handle
                    .join()
                    .unwrap_or_else(|_| (targets[index].clone(), None))
            })
            .collect::<Vec<_>>()
    });
    let native_command_results = std::thread::scope(|scope| {
        let handles = targets
            .iter()
            .filter(|(_, provider)| provider == "claudeAgent")
            .map(|(instance_id, provider)| {
                let instance_id = instance_id.clone();
                let provider = provider.clone();
                scope.spawn(move || {
                    let result = client.call(
                        "provider.listCommands",
                        json!({"provider": provider, "instanceId": instance_id, "cwd": null}),
                    );
                    ((instance_id, provider), result)
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_else(|_| (("".into(), "".into()), None)))
            .filter(|((instance_id, provider), _)| !instance_id.is_empty() && !provider.is_empty())
            .collect::<Vec<_>>()
    });
    let merged = merge_model_catalog_results(results);
    let mut options = merged.options;
    let mut instances = merged.instances;
    let failed = merged.failed_providers;
    let attempted = merged.attempted;
    let failed_attempts = merged.failed_attempts;
    let mut instance_order = merged.instance_order;
    let runtime_descriptors = merged.runtime_descriptors;
    let mut native_commands = merged.native_commands_by_instance;
    for ((instance_id, provider), result) in native_command_results {
        // Upstream treats a failed command query as unavailable rather than
        // permanently pending, so record an empty successful-shape list on errors.
        native_commands.insert(
            (instance_id, provider),
            result.as_ref().map(parse_native_command_names).unwrap_or_default(),
        );
    }
    append_custom_model_options(
        &mut options,
        &mut instances,
        &mut instance_order,
        &merged.scoped_dynamic_id_counts,
        &merged.dynamic_slugs_by_instance,
        custom_rows,
    );
    let replace_catalog = attempted == 0 || !options.is_empty() || failed_attempts < attempted;
    handle.update(move |s, _tx| {
        // upstream never toasts about unavailable CLIs: the state is visible on
        // the providers settings rows only.
        s.providers_failed = failed;
        s.model_native_commands = native_commands;
        if replace_catalog {
            s.models = options;
            s.model_instances = instances;
            s.model_instance_order = instance_order;
            s.model_runtime_descriptors = runtime_descriptors;
        }
        if !crate::apply_sticky_model_selection(s) {
            crate::apply_default_or_available_model_selection(s);
        }
        if let Some((provider, instance_id, _, _)) = crate::selected_model_runtime_context(s) {
            crate::bridge::queue_provider_agents_fetch(s, &provider, &instance_id);
        }
    });
}

pub fn start(handle: AppHandle<ShellState>) {
    std::thread::spawn(move || {
        let mut reported_unreachable = false;
        loop {
            let _launch = crate::backend::ensure_backend();
            let Some(client) = Client::connect() else {
                if !reported_unreachable {
                    reported_unreachable = true;
                    handle.update(|s, _tx| {
                        s.status = "backend unreachable — retrying…".into();
                    });
                }
                std::thread::sleep(Duration::from_secs(3));
                continue;
            };
            reported_unreachable = false;
            if let Ok(mut guard) = crate::commands::client_cell().lock() {
                *guard = Some(client.clone());
            }
            handle.update(|s, _tx| {
                s.status = "connected".into();
            });
            if let Ok(Some(config)) = client.call_result("server.getConfig", json!({})) {
                let keybindings = config
                    .get("keybindings")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let default_keybindings = config
                    .get("defaultKeybindings")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let keybindings_config_path = config
                    .get("keybindingsConfigPath")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let server_cwd = config
                    .get("cwd")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let home_dir = config
                    .get("homeDir")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let editor_label = crate::commands::preferred_editor_label(&config);
                let groups_root = config.get("groupsWorkspaceRoot")
                    .and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
                let chat_workspace_root = config
                    .get("chatWorkspaceRoot")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                #[cfg(target_os = "macos")]
                crate::quick_chat::sync(&handle, &keybindings);
                handle.update(move |s, _tx| {
                    s.keybindings = keybindings;
                    s.default_keybindings = default_keybindings;
                    s.keybindings_loaded = true;
                    s.keybindings_config_path = keybindings_config_path;
                    s.server_cwd = server_cwd;
                    s.home_dir = home_dir;
                    s.preferred_editor = editor_label;
                    s.groups_workspace_root = groups_root;
                    s.studio_workspace_root = config["studioWorkspaceRoot"].as_str().unwrap_or_default().to_owned();
                    s.chat_workspace_root = chat_workspace_root;
                });
            }
            {
                // server.subscribeConfig invalidates the server config when the
                // keybindings file changes upstream. The command queue owns the
                // refetch so external edits become active without a restart.
                let stream_client = client.clone();
                let stream_handle = handle.clone();
                std::thread::spawn(move || {
                    stream_client.call_stream("server.subscribeConfig", json!({}), move |values| {
                        for event in values.iter().filter(|event| {
                            event.get("type").and_then(serde_json::Value::as_str)
                                == Some("configUpdated")
                        }) {
                            crate::commands::send(
                                crate::commands::ShellCommand::RefreshKeybindings,
                            );
                            let issue = event
                                .get("payload")
                                .and_then(|payload| payload.get("issues"))
                                .and_then(serde_json::Value::as_array)
                                .and_then(|issues| {
                                    issues.iter().find(|issue| {
                                        issue
                                            .get("kind")
                                            .and_then(serde_json::Value::as_str)
                                            .is_some_and(|kind| kind.starts_with("keybindings."))
                                    })
                                });
                            if let Some(issue) = issue {
                                let body = issue
                                    .get("message")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("Invalid keybindings configuration.")
                                    .to_string();
                                stream_handle.update(move |s, _tx| {
                                    let title = "Invalid keybindings configuration";
                                    if s.toasts
                                        .iter()
                                        .any(|toast| toast.title == title && toast.body == body)
                                    {
                                        return;
                                    }
                                    let id =
                                        s.toasts.iter().map(|toast| toast.id).max().unwrap_or(0)
                                            + 1;
                                    let action_path = s.keybindings_config_path.clone();
                                    s.toasts.push(crate::state::ToastRow {
                                        id,
                                        title: title.into(),
                                        body,
                                        action_label: "Open keybindings.json".into(),
                                        action_path,
                                        ..Default::default()
                                    });
                                });
                            }
                        }
                    });
                });
            }
            {
                let stream_client = client.clone();
                let stream_handle = handle.clone();
                std::thread::spawn(move || {
                    stream_client.call_stream("server.subscribeKeepAwake", json!({}), move |values| {
                        for value in values {
                            if let Some(state) = value.get("keepAwake").cloned() {
                                stream_handle.update(move |s, _| s.general.apply_power(&state));
                            }
                        }
                    });
                });
            }
            {
                // server.subscribeSettings mirrors upstream server-owned provider
                // enablement into the shell without waiting for a restart.
                let stream_client = client.clone();
                let stream_handle = handle.clone();
                std::thread::spawn(move || {
                    let refresh_client = stream_client.clone();
                    let mut initial_snapshot = true;
                    stream_client.call_stream("server.subscribeSettings", json!({}), move |values| {
                        for value in values.iter() {
                            if let Some(settings) = value.get("settings") {
                                apply_server_provider_settings(settings, &stream_handle);
                                // The opening snapshot is immediately followed by the
                                // startup sync+fetch below. Later events must refetch:
                                // provider instances and custom model lists affect the
                                // catalog even when enablement did not change.
                                if initial_snapshot {
                                    initial_snapshot = false;
                                } else {
                                    fetch_model_catalog(&refresh_client, &stream_handle);
                                }
                            }
                        }
                    });
                });
            }
            {
                // server.subscribeProviderStatuses streams upstream health
                // projections as probes and settings-only overlays change.
                let stream_client = client.clone();
                let stream_handle = handle.clone();
                std::thread::spawn(move || {
                    stream_client.call_stream("server.subscribeProviderStatuses", json!({}), move |values| {
                        for value in values.iter() {
                            if value.get("providers").and_then(serde_json::Value::as_array).is_some() {
                                let snapshot = value.clone();
                                stream_handle.update(move |s, _tx| {
                                    state::apply_provider_rows_snapshot(s, &snapshot);
                                });
                            }
                        }
                    });
                });
            }
            sync_server_provider_settings(&client, &handle);
            fetch_model_catalog(&client, &handle);
            if let Some(snap) = client.call("orchestration.getShellSnapshot", json!({})) {
                let first_thread = snap
                    .get("threads")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|rows| rows.first())
                    .and_then(|t| t.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string);
                let domain_after_sequence = snap
                    .get("snapshotSequence")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0);
                handle.update(move |s, _tx| {
                    #[cfg(target_os = "macos")]
                    { s.island.online = true; }
                    s.mates.online = true;
                    s.rail_usage.online = true;
                    state::apply_snapshot(s, &snap);
                    crate::commands::sync_thread_streams(s);
                });
                // upstream boots to the empty-thread home; no thread is auto-selected.
                let _ = first_thread;
                {
                    let stream_client = client.clone();
                    let fetch_client = client.clone();
                    let stream_handle = handle.clone();
                    std::thread::spawn(move || {
                        stream_client.call_stream(
                            "orchestration.subscribeDomainEvents",
                            json!({ "afterSequence": domain_after_sequence }),
                            move |values| {
                                let mut thread_ids = std::collections::BTreeSet::new();
                                for event in &values {
                                    if event.get("type").and_then(serde_json::Value::as_str)
                                        != Some("thread.turn-diff-completed")
                                    {
                                        continue;
                                    }
                                    if let Some(thread_id) = event
                                        .get("payload")
                                        .and_then(|payload| payload.get("threadId"))
                                        .and_then(serde_json::Value::as_str)
                                    {
                                        thread_ids.insert(thread_id.to_string());
                                    }
                                }
                                if thread_ids.is_empty() {
                                    return;
                                }
                                let thread_ids: Vec<String> = thread_ids.into_iter().collect();
                                let snapshot =
                                    fetch_client.call("orchestration.getShellSnapshot", json!({}));
                                stream_handle.update(move |s, tx| {
                                    if let Some(snapshot) = snapshot.as_ref() {
                                        state::apply_snapshot(s, snapshot);
                                    }
                                    let changed = state::invalidate_settled_turn_project_discovery_for_threads(
                                        s, &thread_ids,
                                    );
                                    if changed {
                                        tx.wake_after(Duration::ZERO);
                                    }
                                });
                            },
                        );
                    });
                }
            }
            {
                std::thread::spawn(|| {
                    crate::commands::send(crate::commands::ShellCommand::FetchDevServers);
                });
            }
            {
                let stream_client = client.clone();
                let stream_handle = handle.clone();
                std::thread::spawn(move || {
                    stream_client.call_stream(
                        "projects.subscribeDevServerEvents",
                        json!({}),
                        move |values| {
                            for event in &values {
                                let event = event.clone();
                                let event_handle = stream_handle.clone();
                                event_handle.update(move |s, _tx| {
                                    state::apply_dev_server_event(s, &event);
                                });
                            }
                            if !values.is_empty() {
                                crate::commands::send(
                                    crate::commands::ShellCommand::FetchLocalServers,
                                );
                            }
                        },
                    );
                });
            }
            {
                // upstream: provider CLI versions are probed in the background so
                // the settings rows and the update toast reflect reality.
                std::thread::spawn(|| {
                    crate::commands::send(crate::commands::ShellCommand::RefreshProviders);
                    crate::commands::send(crate::commands::ShellCommand::ModsRefresh);
                });
            }
            if let Ok(test_msg) = std::env::var("SYNARA_TEST_SEND") {
                let test_handle = handle.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    test_handle.update(move |s, _| crate::commands::submit_message(s, test_msg, Vec::new(), false));
                });
            }
            let (tx, rx) = channel::<()>();
            let streamer = client.clone();
            std::thread::spawn(move || {
                streamer.call_stream("orchestration.subscribeShell", json!({}), move |_values| {
                    let _ = tx.send(());
                });
            });
            {
                let todos = client.clone();
                let ui = handle.clone();
                std::thread::spawn(move || {
                    todos.call_stream("todo.subscribe", json!({}), move |events| {
                        ui.update(move |s, _| crate::tasks::apply_events(s, events));
                    });
                });
            }
            {
                // Let the command worker serialize list refreshes with local writes.
                // A late event after reconnect only invalidates the current list.
                let automations = client.clone();
                std::thread::spawn(move || {
                    automations.call_stream("automation.subscribe", json!({}), move |events| {
                        if !events.is_empty() {
                            crate::commands::send(crate::commands::ShellCommand::FetchAutomations);
                        }
                    });
                });
            }
            {
                // Terminal output events stream the live scrollback into the dock pane.
                let term_streamer = client.clone();
                let term_handle = handle.clone();
                std::thread::spawn(move || {
                    term_streamer.call_stream("terminal.subscribeEvents", json!({}), move |values| {
                        for ev in &values {
                            let kind = ev.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
                            let thread_id = ev
                                .get("threadId")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let terminal_id = ev
                                .get("terminalId")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if thread_id.is_empty() || terminal_id.is_empty() {
                                continue;
                            }
                            if kind == "output" {
                                let data = ev
                                    .get("data")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                if data.is_empty() {
                                    continue;
                                }
                                let ack_bytes = ev
                                    .get("byteLength")
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(data.len() as u64);
                                let sequence = ev.get("sequence").and_then(serde_json::Value::as_u64);
                                let state_thread = thread_id.clone();
                                let state_terminal = terminal_id.clone();
                                let (written_tx, written_rx) = channel();
                                term_handle.update(move |s, _tx| {
                                    s.terminal_running.insert(crate::state::ShellState::terminal_storage_key(
                                        &state_thread,
                                        &state_terminal,
                                    ));
                                    if state_terminal == "dock-terminal" {
                                        s.terminal_active = true;
                                    }
                                    s.append_terminal_output_for(&state_thread, &state_terminal, &data, sequence);
                                    let _ = written_tx.send(());
                                });
                                // Match upstream xterm write acknowledgements: the backend may
                                // only resume after the renderer has consumed this chunk.
                                let _ = written_rx.recv();
                                crate::commands::send(crate::commands::ShellCommand::TerminalAckOutput(
                                    thread_id,
                                    terminal_id,
                                    ack_bytes,
                                ));
                            } else if kind == "started" || kind == "restarted" {
                                let history = ev
                                    .get("snapshot")
                                    .and_then(|sn| sn.get("history"))
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                let output_seq = ev
                                    .get("snapshot")
                                    .and_then(|sn| sn.get("outputSeq"))
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(0);
                                let replay_preamble = ev
                                    .get("snapshot")
                                    .and_then(|sn| sn.get("replayPreamble"))
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                term_handle.update(move |s, _tx| {
                                    let key = crate::state::ShellState::terminal_storage_key(
                                        &thread_id,
                                        &terminal_id,
                                    );
                                    s.terminal_running.insert(key.clone());
                                    s.terminal_activity_running.remove(&key);
                                    s.terminal_activity_agent.remove(&key);
                                    s.terminal_cli_kind.remove(&key);
                                    if terminal_id == "dock-terminal" {
                                        s.terminal_active = true;
                                    } else {
                                        s.terminal_workspace_mut(&thread_id).has_session = true;
                                        crate::persist_terminal_workspaces(s);
                                    }
                                    s.set_terminal_output_with_replay_for(
                                        &thread_id,
                                        &terminal_id,
                                        history.clone(),
                                        output_seq,
                                        &replay_preamble,
                                    );
                                });
                            } else if kind == "cleared" {
                                term_handle.update(move |s, _tx| {
                                    s.clear_terminal_output_for(&thread_id, &terminal_id);
                                });
                            } else if kind == "activity" {
                                let running = ev
                                    .get("hasRunningSubprocess")
                                    .and_then(serde_json::Value::as_bool)
                                    .unwrap_or(false);
                                let agent_state = ev
                                    .get("agentState")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string);
                                let cli_kind = ev
                                    .get("cliKind")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string);
                                term_handle.update(move |s, _tx| {
                                    let key = crate::state::ShellState::terminal_storage_key(
                                        &thread_id,
                                        &terminal_id,
                                    );
                                    if running {
                                        s.terminal_activity_running.insert(key.clone());
                                    } else {
                                        s.terminal_activity_running.remove(&key);
                                    }
                                    // Upstream agent-state drives the visual
                                    // state: attention/review/running, cleared
                                    // when the backend reports none.
                                    match agent_state {
                                        Some(state) => {
                                            s.terminal_activity_agent.insert(key.clone(), state);
                                        }
                                        None => {
                                            s.terminal_activity_agent.remove(&key);
                                        }
                                    }
                                    // Provider CLI attribution brands the
                                    // terminal with the detected CLI kind;
                                    // cleared attribution removes the branding.
                                    match cli_kind {
                                        Some(kind) => {
                                            s.terminal_cli_kind.insert(key, kind);
                                        }
                                        None => {
                                            s.terminal_cli_kind.remove(&key);
                                        }
                                    }
                                });
                            } else if kind == "exited" {
                                term_handle.update(move |s, _tx| {
                                    let exited_key = crate::state::ShellState::terminal_storage_key(
                                        &thread_id,
                                        &terminal_id,
                                    );
                                    // upstream: the sign-in window keeps the login's final output
                                    // visible and re-checks the account instead of discarding both.
                                    let sign_in_match = s
                                        .provider_sign_in
                                        .as_ref()
                                        .map(|d| d.thread_id == thread_id && d.terminal_id == terminal_id)
                                        .unwrap_or(false);
                                    if sign_in_match {
                                        if let Some(d) = s.provider_sign_in.as_mut() {
                                            d.exited = true;
                                            d.opening = false;
                                        }
                                        s.terminal_running.remove(&exited_key);
                                        s.terminal_activity_running.remove(&exited_key);
                                        s.terminal_activity_agent.remove(&exited_key);
                                        s.terminal_cli_kind.remove(&exited_key);
                                        crate::commands::send(crate::commands::ShellCommand::RefreshProviders);
                                        return;
                                    }
                                    s.terminal_running.remove(&exited_key);
                                    s.terminal_activity_running.remove(&exited_key);
                                    s.terminal_activity_agent.remove(&exited_key);
                                    s.terminal_cli_kind.remove(&exited_key);
                                    s.remove_terminal_emulator(&thread_id, &terminal_id);
                                    if s
                                        .terminal_close_confirm
                                        .as_ref()
                                        .map(|(thread, terminal)| {
                                            thread == &thread_id && terminal == &terminal_id
                                        })
                                        .unwrap_or(false)
                                    {
                                        s.terminal_close_confirm = None;
                                    }
                                    if terminal_id == "dock-terminal" {
                                        s.terminal_active = false;
                                    } else {
                                        let key = crate::state::ShellState::terminal_storage_key(
                                            &thread_id,
                                            &terminal_id,
                                        );
                                        s.terminal_outputs.remove(&key);
                                        if let Some(workspace) = s.terminal_workspaces.get_mut(&thread_id) {
                                            if workspace.terminal_open {
                                                crate::close_terminal_in_workspace_state(workspace, &terminal_id);
                                                crate::persist_terminal_workspaces(s);
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    });
                });
            }
            if std::env::var("SYNARA_DESIGN_CANVAS").as_deref() == Ok("1") {
                handle.update(|s, _| {
                    s.canvas.unlocked_local = true;
                    if s.canvas.active_work_id == "work-local" {
                        s.canvas_library.show(crate::canvas_library::Section::Recent);
                    }
                });
            }
            {
                // Live Synara Design canvas events stream (agent edits, comments, pages).
                let canvas_streamer = client.clone();
                let canvas_handle = handle.clone();
                std::thread::spawn(move || {
                    canvas_streamer.call_stream("canvas.subscribe", json!({}), move |values| {
                        canvas_handle.update(move |s, _tx| {
                            if s.canvas_library.visible {
                                crate::commands::send(crate::commands::ShellCommand::CanvasList(s.canvas_library.section));
                            } else if !s.canvas.active_work_id.is_empty()
                                && s.canvas.active_work_id != "work-local"
                            {
                                // Library changes can affect read-only status via an ancestor folder.
                                if values.iter().all(|event| event["scope"] == "work"
                                    && event["workId"] != s.canvas.active_work_id)
                                {
                                    return;
                                }
                                crate::commands::send(crate::commands::ShellCommand::CanvasRefresh(
                                    s.canvas.active_work_id.clone(),
                                ));
                            } else if s.billing_access == "granted" {
                                crate::commands::send(crate::commands::ShellCommand::CanvasList(s.canvas_library.section));
                            }
                        });
                    });
                });
            }
            while rx.recv().is_ok() {
                // Coalesce bursts of shell notifications into a single snapshot RPC.
                while rx.try_recv().is_ok() {}
                let Some(snap) = client.call("orchestration.getShellSnapshot", json!({})) else {
                    continue;
                };
                handle.update(move |s, _tx| {
                    state::apply_snapshot(s, &snap);
                });
            }
            if let Ok(mut guard) = crate::commands::client_cell().lock() {
                *guard = None;
            }
            handle.update(|s, _tx| {
                #[cfg(target_os = "macos")]
                crate::island::disconnect(s);
                crate::mates::disconnect(s);
                crate::hubs::disconnect(s);
                s.rail_usage.disconnect();
                s.voice = None;
                s.analytics.disconnect();
                s.task_revision = s.task_revision.wrapping_add(1);
                s.task_load = crate::tasks::Load::Failed;
                s.status = "connection dropped — reconnecting…".into();
            });
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}
